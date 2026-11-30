//! The stdio JSON-RPC server: reads framed messages, dispatches `db/*`
//! methods to the engine, and writes responses and notifications through a
//! single writer task so frames never interleave.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use dbcore_domain::{Credentials, SecretString};
use dbcore_engine::{
    DEFAULT_CHUNK_ROWS, DriverRegistry, EngineConfig, ExecTarget, PreparedExecution, QueryEvent,
    QueryEventSink, QueryId, ResultId, ResultStore, SessionId, SessionManager,
};
use dbcore_protocol::{
    self as wire, Cell, ErrorCode, MAX_PAGE_LIMIT, PROTOCOL_VERSION, methods, rpc_codes,
};
use dbcore_sql::offsets::{byte_to_utf16, utf16_to_byte};
use futures::FutureExt as _;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::mpsc;

use crate::convert;
use crate::framing::{read_message, write_message};
use crate::rpc::{Incoming, Notification, Response, RpcError};

/// Queues outgoing frames for the writer task.
#[derive(Clone, Debug)]
struct Outbox(mpsc::UnboundedSender<Outgoing>);

#[derive(Debug)]
enum Outgoing {
    Frame(Vec<u8>),
    /// Flush everything queued so far, then stop.
    Close,
}

impl Outbox {
    fn send_json<T: Serialize>(&self, message: &T) {
        match serde_json::to_vec(message) {
            Ok(body) => {
                let _ = self.0.send(Outgoing::Frame(body));
            }
            Err(err) => tracing::error!(error = %err, "failed to encode an outgoing message"),
        }
    }

    fn respond(&self, id: Value, result: Result<Value, RpcError>) {
        let response = match result {
            Ok(value) => Response::ok(id, value),
            Err(error) => Response::err(id, error),
        };
        self.send_json(&response);
    }
}

/// Forwards engine events as `db/queryEvent` notifications.
#[derive(Debug)]
struct EventForwarder(Outbox);

impl QueryEventSink for EventForwarder {
    fn emit(&self, event: QueryEvent) {
        self.0.send_json(&Notification {
            jsonrpc: "2.0",
            method: methods::QUERY_EVENT,
            params: convert::query_event(event),
        });
    }
}

#[derive(Debug)]
struct Server {
    engine: SessionManager,
    results: Arc<ResultStore>,
    out: Outbox,
    initialized: AtomicBool,
    shutdown_requested: AtomicBool,
}

enum Flow {
    Continue,
    Exit(u8),
}

/// Serves one client until `exit` or end of input, and returns the process
/// exit code (0 after an orderly `shutdown`, 1 otherwise, per LSP).
pub async fn serve<R, W>(reader: R, writer: W, registry: DriverRegistry) -> u8
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel();
    let writer_task = tokio::spawn(async move {
        let mut writer = writer;
        while let Some(Outgoing::Frame(body)) = rx.recv().await {
            if let Err(err) = write_message(&mut writer, &body).await {
                tracing::error!(error = %err, "stdout closed; stopping the writer");
                break;
            }
        }
    });

    let out = Outbox(tx);
    let results = Arc::new(ResultStore::new(DEFAULT_CHUNK_ROWS));
    let engine = SessionManager::new(
        registry,
        results.clone(),
        Arc::new(EventForwarder(out.clone())),
        EngineConfig::default(),
    );
    let server = Arc::new(Server {
        engine,
        results,
        out: out.clone(),
        initialized: AtomicBool::new(false),
        shutdown_requested: AtomicBool::new(false),
    });

    let mut reader = BufReader::new(reader);
    let code = loop {
        match read_message(&mut reader).await {
            Ok(Some(body)) => {
                if let Flow::Exit(code) = server.handle_frame(&body).await {
                    break code;
                }
            }
            Ok(None) => {
                tracing::info!("stdin closed");
                break u8::from(!server.shutdown_requested.load(Ordering::SeqCst));
            }
            Err(err) => {
                tracing::error!(error = %err, "unreadable input frame; exiting");
                break 1;
            }
        }
    };

    server.engine.disconnect_all().await;
    let _ = out.0.send(Outgoing::Close);
    let _ = writer_task.await;
    code
}

impl Server {
    async fn handle_frame(self: &Arc<Self>, body: &[u8]) -> Flow {
        let message: Incoming = match serde_json::from_slice(body) {
            Ok(message) => message,
            Err(_) => {
                self.out.respond(
                    Value::Null,
                    Err(RpcError::new(
                        rpc_codes::PARSE_ERROR,
                        ErrorCode::InvalidParams,
                        "the message is not valid JSON-RPC",
                    )),
                );
                return Flow::Continue;
            }
        };

        match (message.id, message.method) {
            (Some(id), Some(method)) => self.handle_request(id, method, message.params).await,
            (None, Some(method)) => self.handle_notification(&method, message.params),
            // A response to a server-to-client request; the core sends none.
            (Some(_), None) => Flow::Continue,
            (None, None) => {
                self.out.respond(
                    Value::Null,
                    Err(RpcError::new(
                        rpc_codes::INVALID_REQUEST,
                        ErrorCode::InvalidParams,
                        "the message has neither an id nor a method",
                    )),
                );
                Flow::Continue
            }
        }
    }

    async fn handle_request(
        self: &Arc<Self>,
        id: Value,
        method: String,
        params: Option<Value>,
    ) -> Flow {
        match method.as_str() {
            methods::INITIALIZE => {
                let result = self.initialize(params);
                self.out.respond(id, result);
                return Flow::Continue;
            }
            methods::SHUTDOWN => {
                self.shutdown_requested.store(true, Ordering::SeqCst);
                self.engine.disconnect_all().await;
                self.out.respond(id, Ok(Value::Null));
                return Flow::Continue;
            }
            _ => {}
        }
        if !self.initialized.load(Ordering::SeqCst) {
            self.out.respond(
                id,
                Err(RpcError::new(
                    rpc_codes::SERVER_NOT_INITIALIZED,
                    ErrorCode::InvalidParams,
                    "the core has not been initialized",
                )),
            );
            return Flow::Continue;
        }

        // Requests run concurrently so a slow fetch never delays db/cancel.
        let server = self.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let outcome = AssertUnwindSafe(async {
                if method == methods::EXECUTE {
                    server
                        .prepare_execute(params)
                        .map(|(response, execution)| (response, Some(execution)))
                } else {
                    server
                        .dispatch(&method, params)
                        .await
                        .map(|response| (response, None))
                }
            })
            .catch_unwind()
            .await;
            let result = outcome.unwrap_or_else(|_| {
                tracing::error!(method = %method, "request handler panicked");
                Err(RpcError::internal(
                    "the core failed while handling the request",
                ))
            });
            let level_ok = result.is_ok();
            match result {
                Ok((response, execution)) => {
                    server.out.respond(id, Ok(response));
                    if let Some(execution) = execution {
                        execution.submit();
                    }
                }
                Err(err) => server.out.respond(id, Err(err)),
            }
            tracing::debug!(
                method = %method,
                ok = level_ok,
                elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
                "request handled"
            );
        });
        Flow::Continue
    }

    fn handle_notification(&self, method: &str, params: Option<Value>) -> Flow {
        match method {
            methods::EXIT => {
                return Flow::Exit(u8::from(!self.shutdown_requested.load(Ordering::SeqCst)));
            }
            methods::DISPOSE_RESULT => {
                if let Ok(p) = parse::<wire::DisposeResultParams>(params) {
                    self.results.dispose(&ResultId::from(p.result_id));
                }
            }
            // `initialized` needs no action; `$/cancelRequest` is advisory
            // and Phase 0 requests finish quickly (queries cancel through
            // db/cancel).
            _ => tracing::trace!(method, "notification ignored"),
        }
        Flow::Continue
    }

    fn initialize(&self, params: Option<Value>) -> Result<Value, RpcError> {
        if self.initialized.load(Ordering::SeqCst) {
            return Err(RpcError::new(
                rpc_codes::INVALID_REQUEST,
                ErrorCode::InvalidParams,
                "initialize was already called",
            ));
        }
        let params: wire::InitializeParams = parse(params)?;
        if let Some(options) = &params.initialization_options
            && options.protocol_version != PROTOCOL_VERSION
        {
            return Err(RpcError::new(
                rpc_codes::INVALID_REQUEST,
                ErrorCode::UnsupportedProtocol,
                format!(
                    "the client speaks protocol {} but this core speaks protocol {PROTOCOL_VERSION}",
                    options.protocol_version
                ),
            ));
        }
        self.initialized.store(true, Ordering::SeqCst);
        tracing::info!(protocol_version = PROTOCOL_VERSION, "initialized");
        to_value(&wire::InitializeResult {
            capabilities: wire::LspServerCapabilities {},
            server_info: wire::ServerInfo {
                name: env!("CARGO_PKG_NAME").into(),
                version: env!("CARGO_PKG_VERSION").into(),
            },
            protocol_version: PROTOCOL_VERSION,
            drivers: self
                .engine
                .drivers()
                .into_iter()
                .map(convert::driver_name)
                .collect(),
        })
    }

    async fn dispatch(&self, method: &str, params: Option<Value>) -> Result<Value, RpcError> {
        match method {
            methods::CONNECT => self.connect(params).await,
            methods::DISCONNECT => {
                let p: wire::DisconnectParams = parse(params)?;
                self.engine
                    .disconnect(&SessionId::from(p.session_id))
                    .await?;
                to_value(&wire::EmptyResult {})
            }
            methods::FETCH_ROWS => self.fetch_rows(params),
            methods::CANCEL => {
                let p: wire::CancelParams = parse(params)?;
                self.engine.cancel(&QueryId::from(p.query_id)).await?;
                to_value(&wire::EmptyResult {})
            }
            methods::PING => to_value(&wire::EmptyResult {}),
            _ => Err(RpcError::new(
                rpc_codes::METHOD_NOT_FOUND,
                ErrorCode::MethodNotFound,
                format!("unknown method {method}"),
            )),
        }
    }

    async fn connect(&self, params: Option<Value>) -> Result<Value, RpcError> {
        // Parse errors can echo field values, so never include serde's
        // message: the params carry a secret.
        let p: wire::ConnectParams = params
            .ok_or(())
            .and_then(|v| serde_json::from_value(v).map_err(|_| ()))
            .map_err(|()| RpcError::invalid_params("invalid db/connect params"))?;
        let credentials = p
            .secret
            .map_or_else(Credentials::none, |secret: SecretString| {
                Credentials::with_password(secret)
            });
        let info = self
            .engine
            .connect(convert::connect_config(p.config), credentials)
            .await?;
        tracing::info!(profile_id = %p.profile_id, session_id = %info.session_id, "connected");
        to_value(&wire::ConnectResult {
            session_id: info.session_id.to_string(),
            server_version: info.server_version,
            capabilities: convert::capabilities(info.capabilities),
        })
    }

    fn prepare_execute(
        &self,
        params: Option<Value>,
    ) -> Result<(Value, PreparedExecution), RpcError> {
        let p: wire::ExecuteParams = parse(params)?;
        let target = match p.cursor_offset {
            None => ExecTarget::Verbatim,
            Some(offset) => ExecTarget::Cursor {
                byte_offset: usize::try_from(offset)
                    .ok()
                    .and_then(|o| utf16_to_byte(&p.sql, o))
                    .ok_or_else(|| RpcError::invalid_params("cursorOffset is outside the text"))?,
            },
        };
        let execution =
            self.engine
                .prepare_execute(&SessionId::from(p.session_id), &p.sql, target)?;
        let accepted = execution.accepted();
        let to_utf16 = |byte: usize| {
            byte_to_utf16(&p.sql, byte)
                .and_then(|o| u32::try_from(o).ok())
                .ok_or_else(|| RpcError::internal("statement range is not on a character boundary"))
        };
        let response = to_value(&wire::ExecuteResult {
            query_id: accepted.query_id.to_string(),
            statement_range: wire::TextRange {
                start: to_utf16(accepted.statement.start)?,
                end: to_utf16(accepted.statement.end)?,
            },
        })?;
        Ok((response, execution))
    }

    fn fetch_rows(&self, params: Option<Value>) -> Result<Value, RpcError> {
        let p: wire::FetchRowsParams = parse(params)?;
        if p.limit > MAX_PAGE_LIMIT {
            return Err(RpcError::invalid_params(format!(
                "limit {} exceeds the maximum page size of {MAX_PAGE_LIMIT}",
                p.limit
            )));
        }
        let limit = usize::try_from(p.limit).unwrap_or(0);
        let page = self
            .results
            .fetch_rows(&ResultId::from(p.result_id), p.offset, limit)?;
        to_value(&wire::FetchRowsResult {
            rows: page
                .rows
                .iter()
                .map(|row| row.iter().map(Cell::from).collect())
                .collect(),
            total_known: page.total_known,
            complete: page.complete,
            truncated: page.truncated,
        })
    }
}

fn parse<T: DeserializeOwned>(params: Option<Value>) -> Result<T, RpcError> {
    serde_json::from_value(params.unwrap_or(Value::Null))
        .map_err(|err| RpcError::invalid_params(format!("invalid params: {err}")))
}

fn to_value<T: Serialize>(value: &T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|_| RpcError::internal("failed to encode the result"))
}
