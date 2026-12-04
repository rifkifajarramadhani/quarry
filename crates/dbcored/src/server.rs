//! The stdio JSON-RPC server: reads framed messages, dispatches `db/*`
//! methods to the engine, and writes responses and notifications through a
//! single writer task so frames never interleave.

use std::collections::HashMap;
use std::ops::Range;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

const JOB_SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

use dbcore_domain::{Credentials, SecretString};
use dbcore_engine::{
    DriverRegistry, EngineConfig, ExecTarget, PreparedExecution, QueryEvent, QueryEventSink,
    QueryId, ResultId, ResultStore, SessionId, SessionManager, StoreConfig,
};
use dbcore_protocol::{
    self as wire, Cell, ErrorCode, MAX_PAGE_LIMIT, PROTOCOL_VERSION, methods, rpc_codes,
};
use dbcore_sql::offsets::{bytes_to_utf16_sorted, utf16_to_byte};
use futures::FutureExt as _;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::convert;
use crate::framing::{read_message, write_message};
use crate::jobs::JobManager;
use crate::rpc::{Incoming, Notification, Response, RpcError};
use crate::sql_language::SqlLanguage;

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
    fn is_closed(&self) -> bool {
        self.0.is_closed()
    }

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

    fn emit_job_event(&self, job_id: &str, event: wire::JobEvent) {
        self.send_json(&Notification {
            jsonrpc: "2.0",
            method: methods::JOB_EVENT,
            params: wire::JobEventParams {
                job_id: job_id.to_owned(),
                event,
            },
        });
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
    /// Built by `initialize`, which carries the storage location and limits.
    core: OnceLock<Core>,
    /// Moved into the engine by `initialize`.
    registry: Mutex<Option<DriverRegistry>>,
    out: Outbox,
    shutdown_requested: AtomicBool,
    cancel_requests: Mutex<HashMap<Value, Option<oneshot::Sender<()>>>>,
}

#[derive(Debug)]
struct Core {
    known_hosts: Option<PathBuf>,
    pgpass_dir: PathBuf,
    engine: Arc<SessionManager>,
    language: SqlLanguage,
    results: Arc<ResultStore>,
    jobs: Arc<JobManager>,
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
    let server = Arc::new(Server {
        core: OnceLock::new(),
        registry: Mutex::new(Some(registry)),
        out: out.clone(),
        shutdown_requested: AtomicBool::new(false),
        cancel_requests: Mutex::new(HashMap::new()),
    });

    let mut reader = BufReader::new(reader);
    let code = loop {
        if out.is_closed() {
            tracing::error!("stdout writer stopped; exiting");
            break 1;
        }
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

    if let Some(core) = server.core.get() {
        core.jobs.cancel_and_wait(JOB_SHUTDOWN_WAIT).await;
        core.engine.disconnect_all().await;
        core.results.clear();
    }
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
                if let Some(core) = self.core.get() {
                    core.jobs.cancel_and_wait(JOB_SHUTDOWN_WAIT).await;
                    core.engine.disconnect_all().await;
                }
                self.out.respond(id, Ok(Value::Null));
                return Flow::Continue;
            }
            _ => {}
        }
        if self.core.get().is_none() {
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

        // Prepare `db/execute` synchronously on the reader loop so pipelined
        // statements on one session preserve arrival order and the reply is
        // queued before any query event can be emitted.
        if method == methods::EXECUTE {
            let started = Instant::now();
            match self.prepare_query(params) {
                Ok((response, execution)) => {
                    self.out.respond(id, Ok(response));
                    execution.submit();
                }
                Err(err) => self.out.respond(id, Err(err)),
            }
            tracing::debug!(
                method = %method,
                elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
                "request handled"
            );
            return Flow::Continue;
        }

        if method == methods::BROWSE_TABLE {
            let server = self.clone();
            tokio::spawn(async move {
                match server.prepare_browse_table(params).await {
                    Ok((response, execution)) => {
                        server.out.respond(id, Ok(response));
                        execution.submit();
                    }
                    Err(err) => server.out.respond(id, Err(err)),
                }
            });
            return Flow::Continue;
        }

        if matches!(
            method.as_str(),
            methods::IMPORT_DATA | methods::START_BACKUP | methods::START_RESTORE
        ) {
            let server = self.clone();
            tokio::spawn(async move {
                match method.as_str() {
                    methods::IMPORT_DATA => server.handle_import_data(id, params),
                    methods::START_BACKUP => server.handle_start_backup(id, params).await,
                    methods::START_RESTORE => server.handle_start_restore(id, params).await,
                    _ => {}
                }
            });
            return Flow::Continue;
        }

        if method == methods::TRANSACTION {
            match self.queue_transaction(params) {
                Ok(transaction) => {
                    let out = self.out.clone();
                    tokio::spawn(async move {
                        let result = match transaction.await {
                            Ok(()) => to_value(&wire::EmptyResult {}),
                            Err(error) => Err(error.into()),
                        };
                        out.respond(id, result);
                    });
                }
                Err(error) => self.out.respond(id, Err(error)),
            }
            return Flow::Continue;
        }

        let cancellation = if matches!(
            method.as_str(),
            methods::INTROSPECT | methods::CONNECT | methods::TEST_CONNECTION
        ) {
            let (sender, receiver) = oneshot::channel();
            let mut requests = self
                .cancel_requests
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if requests.contains_key(&id) {
                self.out.respond(
                    id,
                    Err(RpcError::invalid_params("duplicate cancellable request ID")),
                );
                return Flow::Continue;
            }
            requests.insert(id.clone(), Some(sender));
            Some(receiver)
        } else {
            None
        };
        // Requests run concurrently so a slow fetch never delays db/cancel.
        let server = self.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let outcome = AssertUnwindSafe(async {
                if let Some(cancellation) = cancellation {
                    tokio::select! {
                        biased;
                        _ = cancellation => Err(RpcError::from(dbcore_engine::EngineError::from(
                            dbcore_domain::DbError::cancelled()
                        ))),
                        result = server.dispatch(&method, params) => result,
                    }
                } else {
                    server.dispatch(&method, params).await
                }
            })
            .catch_unwind()
            .await;
            if matches!(
                method.as_str(),
                methods::INTROSPECT | methods::CONNECT | methods::TEST_CONNECTION
            ) {
                server
                    .cancel_requests
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
            }
            let result = outcome.unwrap_or_else(|_| {
                tracing::error!(method = %method, "request handler panicked");
                Err(RpcError::internal(
                    "the core failed while handling the request",
                ))
            });
            let level_ok = result.is_ok();
            server.out.respond(id, result);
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
            methods::DID_OPEN
            | methods::DID_CHANGE
            | methods::DID_CLOSE
            | methods::BIND_DOCUMENT => {
                if let Ok(core) = self.core() {
                    let language = &core.language;
                    let diagnostics = match method {
                        methods::DID_OPEN => parse::<wire::editor::DocumentOpenParams>(params)
                            .ok()
                            .and_then(|params| {
                                let doc = params.text_document;
                                language.update(&doc.uri, doc.version, doc.text)
                            }),
                        methods::DID_CHANGE => parse::<wire::editor::DocumentChangeParams>(params)
                            .ok()
                            .and_then(|mut params| {
                                let doc = params.text_document;
                                let content = params.content_changes.pop()?;
                                language.update(&doc.uri, doc.version, content.text)
                            }),
                        methods::DID_CLOSE => parse::<wire::editor::DocumentCloseParams>(params)
                            .ok()
                            .and_then(|params| language.close(params.text_document.uri)),
                        _ => parse::<wire::editor::BindDocumentParams>(params)
                            .ok()
                            .and_then(|params| language.bind(&params.uri, params.binding)),
                    };
                    if let Some(params) = diagnostics {
                        self.out.send_json(&Notification {
                            jsonrpc: "2.0",
                            method: methods::DIAGNOSTICS,
                            params,
                        });
                    }
                }
            }
            methods::DISPOSE_RESULT => {
                if let (Ok(p), Some(core)) =
                    (parse::<wire::DisposeResultParams>(params), self.core.get())
                {
                    core.results.dispose(&ResultId::from(p.result_id));
                }
            }
            methods::CANCEL_REQUEST => {
                if let Some(id) = params.as_ref().and_then(|params| params.get("id"))
                    && let Some(Some(sender)) = self
                        .cancel_requests
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get_mut(id)
                        .map(Option::take)
                {
                    let _ = sender.send(());
                }
            }
            _ => tracing::trace!(method, "notification ignored"),
        }
        Flow::Continue
    }

    fn initialize(&self, params: Option<Value>) -> Result<Value, RpcError> {
        let already = || {
            RpcError::new(
                rpc_codes::INVALID_REQUEST,
                ErrorCode::InvalidParams,
                "initialize was already called",
            )
        };
        if self.core.get().is_some() {
            return Err(already());
        }
        let params: wire::InitializeParams = parse(params)?;
        let options = params.initialization_options.unwrap_or_default();
        if options.protocol_version != PROTOCOL_VERSION && options.protocol_version != 0 {
            return Err(RpcError::new(
                rpc_codes::INVALID_REQUEST,
                ErrorCode::UnsupportedProtocol,
                format!(
                    "the client speaks protocol {} but this core speaks protocol {PROTOCOL_VERSION}",
                    options.protocol_version
                ),
            ));
        }
        let registry = self
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(already)?;
        let (engine_config, store_config) = configs(&options);
        let spill_root = store_config.spill_root.clone();
        let results = Arc::new(ResultStore::new(store_config));
        let engine = SessionManager::new(
            registry,
            results.clone(),
            Arc::new(EventForwarder(self.out.clone())),
            engine_config,
        );
        let drivers = engine.drivers();
        let storage_root = options
            .global_storage_path
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        let pgpass_dir = storage_root.as_ref().map_or_else(
            || std::env::temp_dir().join("quarry-pgpass"),
            |p| p.join("pgpass"),
        );
        let pgpass_sweep_dir = pgpass_dir.clone();
        self.core
            .set(Core {
                engine: Arc::new(engine),
                language: SqlLanguage::default(),
                results,
                jobs: Arc::new(JobManager::new()),
                known_hosts: storage_root.map(|path| path.join("ssh").join("known_hosts")),
                pgpass_dir,
            })
            .map_err(|_| already())?;
        // Remove spill and ephemeral pgpass files left by crashed cores, off the startup path.
        tokio::task::spawn_blocking(move || {
            let removed = dbcore_engine::remove_stale_spill(&spill_root);
            if removed > 0 {
                tracing::info!(removed, "removed stale result spill directories");
            }
            let removed_pgpass = crate::pg_backup::remove_stale_pgpass(&pgpass_sweep_dir);
            if removed_pgpass > 0 {
                tracing::info!(removed_pgpass, "removed stale pgpass files");
            }
        });
        tracing::info!(protocol_version = PROTOCOL_VERSION, "initialized");
        to_value(&wire::InitializeResult {
            capabilities: wire::LspServerCapabilities {
                text_document_sync: Some(1),
                hover_provider: Some(true),
                completion_provider: Some(wire::CompletionOptions {
                    trigger_characters: vec![".".into(), " ".into()],
                }),
            },
            server_info: wire::ServerInfo {
                name: env!("CARGO_PKG_NAME").into(),
                version: env!("CARGO_PKG_VERSION").into(),
            },
            protocol_version: PROTOCOL_VERSION,
            query_safety: Some(true),
            ssh_tunnels: Some(true),
            drivers: drivers.into_iter().map(convert::driver_name).collect(),
        })
    }

    /// The engine. Callers run only after the `initialize` check.
    fn core(&self) -> Result<&Core, RpcError> {
        self.core.get().ok_or_else(|| {
            RpcError::new(
                rpc_codes::SERVER_NOT_INITIALIZED,
                ErrorCode::InvalidParams,
                "the core has not been initialized",
            )
        })
    }

    async fn dispatch(
        self: &Arc<Self>,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        match method {
            methods::CONNECT => tokio::time::timeout(
                EngineConfig::default().connect_timeout,
                self.connect(params),
            )
            .await
            .map_err(|_| {
                RpcError::new(
                    rpc_codes::SERVER_ERROR,
                    ErrorCode::Timeout,
                    "connecting timed out",
                )
            })?,
            methods::TEST_CONNECTION => tokio::time::timeout(
                EngineConfig::default().connect_timeout,
                self.test_connection(params),
            )
            .await
            .map_err(|_| {
                RpcError::new(
                    rpc_codes::SERVER_ERROR,
                    ErrorCode::Timeout,
                    "testing the connection timed out",
                )
            })?,
            methods::COMPLETION => {
                let core = self.core()?;
                let items = core.language.complete(&core.engine, parse(params)?).await;
                to_value(&items)
            }
            methods::HOVER => {
                let core = self.core()?;
                let hover = core.language.hover(&core.engine, parse(params)?).await;
                to_value(&hover)
            }
            methods::REFRESH_SCHEMA => {
                let p: wire::DisconnectParams = parse(params)?;
                self.core()?
                    .language
                    .refresh(&SessionId::from(p.session_id));
                to_value(&wire::EmptyResult {})
            }
            methods::SPLIT => {
                let p: wire::SplitParams = parse(params)?;
                let dialect = match p.driver {
                    wire::DriverName::Sqlite => dbcore_sql::Dialect::Sqlite,
                    wire::DriverName::Postgres => dbcore_sql::Dialect::Postgres,
                    wire::DriverName::Mysql => dbcore_sql::Dialect::Mysql,
                };
                let spans = dbcore_sql::split_statements(&p.sql, dialect);
                to_value(&text_ranges(
                    &p.sql,
                    spans.into_iter().map(|span| span.range),
                )?)
            }
            methods::DISCONNECT => {
                let p: wire::DisconnectParams = parse(params)?;
                let core = self.core()?;
                let session = SessionId::from(p.session_id);
                core.language.refresh(&session);
                core.engine.disconnect(&session).await?;
                to_value(&wire::EmptyResult {})
            }
            methods::INTROSPECT => {
                let p: wire::IntrospectParams = parse(params)?;
                let nodes = self
                    .core()?
                    .engine
                    .introspect(
                        &SessionId::from(p.session_id),
                        dbcore_domain::IntrospectQuery::Path(p.path),
                    )
                    .await?;
                to_value(
                    &nodes
                        .into_iter()
                        .map(convert::schema_node)
                        .collect::<Vec<_>>(),
                )
            }
            methods::DESCRIBE_TABLE => self.describe_table(params).await,
            methods::PLAN_TABLE_DDL => self.plan_table_ddl(params),
            methods::FETCH_ROWS => self.fetch_rows(params).await,
            methods::FETCH_CELL => self.fetch_cell(params).await,
            methods::PLAN_TABLE_EDITS => self.plan_table_edits(params).await,
            methods::APPLY_TABLE_EDITS => self.apply_table_edits(params).await,
            methods::EXPORT => {
                let p: wire::ExportParams = parse(params)?;
                let results = self.core()?.results.clone();
                let rows_written = tokio::task::spawn_blocking(move || {
                    crate::export::write_result_with_options(
                        &results,
                        &ResultId::from(p.result_id),
                        p.format,
                        &PathBuf::from(p.target_path),
                        p.options.as_ref(),
                    )
                })
                .await
                .map_err(|_| RpcError::internal("export failed"))??;
                to_value(&wire::ExportResult { rows_written })
            }
            methods::PREVIEW_IMPORT => {
                let p: wire::PreviewImportParams = parse(params)?;
                let preview =
                    tokio::task::spawn_blocking(move || crate::import::preview_import(&p))
                        .await
                        .map_err(|_| RpcError::internal("import preview failed"))??;
                to_value(&preview)
            }
            methods::CANCEL_JOB => {
                let p: wire::CancelJobParams = parse(params)?;
                self.core()?.jobs.cancel(&p.job_id);
                to_value(&wire::EmptyResult {})
            }
            methods::CANCEL => {
                let p: wire::CancelParams = parse(params)?;
                self.core()?
                    .engine
                    .cancel_query(&QueryId::from(p.query_id))
                    .await?;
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

    async fn connect(self: &Arc<Self>, params: Option<Value>) -> Result<Value, RpcError> {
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
        let core = self.core()?;
        let mut config = convert::connect_config(p.config);
        let tunnel = match p.ssh {
            Some(ssh) => Some(
                crate::ssh::open(
                    &mut config,
                    ssh,
                    p.ssh_secret,
                    p.approved_ssh_fingerprint,
                    core.known_hosts.clone(),
                )
                .await?,
            ),
            None => None,
        };
        let closed = tunnel.as_ref().map(dbcore_tunnel::Tunnel::close_listener);
        let resource = tunnel.map(|tunnel| -> Box<dyn Send> { Box::new(tunnel) });
        let info = core
            .engine
            .connect_with_resource(config, credentials, resource)
            .await?;
        if let Some(mut closed) = closed {
            let server = Arc::downgrade(self);
            let session_id = info.session_id.clone();
            tokio::spawn(async move {
                let _ = closed.changed().await;
                if let Some(server) = server.upgrade()
                    && let Ok(core) = server.core()
                    && core.engine.has_session(&session_id)
                {
                    core.language.refresh(&session_id);
                    let _ = core.engine.disconnect(&session_id).await;
                    server.out.send_json(&Notification {
                        jsonrpc: "2.0",
                        method: methods::SESSION_LOST,
                        params: wire::SessionLostParams {
                            session_id: session_id.to_string(),
                        },
                    });
                }
            });
        }
        tracing::info!(session_id = %info.session_id, "connected");
        to_value(&wire::ConnectResult {
            session_id: info.session_id.to_string(),
            server_version: info.server_version,
            capabilities: convert::capabilities(info.capabilities),
        })
    }

    async fn test_connection(&self, params: Option<Value>) -> Result<Value, RpcError> {
        // Parse errors can echo field values, so never include serde's
        // message: the params carry secrets.
        let p: wire::TestConnectionParams = params
            .ok_or(())
            .and_then(|v| serde_json::from_value(v).map_err(|_| ()))
            .map_err(|()| RpcError::invalid_params("invalid db/testConnection params"))?;
        let credentials = p
            .secret
            .map_or_else(Credentials::none, |secret: SecretString| {
                Credentials::with_password(secret)
            });
        let core = self.core()?;
        let mut config = convert::connect_config(p.config);
        let _tunnel = match p.ssh {
            Some(ssh) => Some(
                crate::ssh::open(
                    &mut config,
                    ssh,
                    p.ssh_secret,
                    p.approved_ssh_fingerprint,
                    core.known_hosts.clone(),
                )
                .await?,
            ),
            None => None,
        };
        let info = core.engine.test_connection(config, credentials).await?;
        to_value(&wire::TestConnectionResult {
            server_version: info.server_version,
            latency_ms: info.latency_ms,
            tls_active: info.tls_active,
        })
    }

    fn queue_transaction(
        &self,
        params: Option<Value>,
    ) -> Result<impl Future<Output = Result<(), dbcore_engine::EngineError>> + use<>, RpcError>
    {
        use dbcore_engine::TransactionAction;
        let p: wire::TransactionParams = parse(params)?;
        let action = match p.action {
            wire::TransactionAction::Begin => TransactionAction::Begin,
            wire::TransactionAction::Commit => TransactionAction::Commit,
            wire::TransactionAction::Rollback => TransactionAction::Rollback,
        };
        Ok(self
            .core()?
            .engine
            .queue_transaction(&SessionId::from(p.session_id), action)?)
    }

    fn prepare_query(&self, params: Option<Value>) -> Result<(Value, PreparedExecution), RpcError> {
        let p: wire::ExecuteParams = parse(params)?;
        let target = match p.cursor_offset {
            None => ExecTarget::Script,
            Some(offset) => ExecTarget::Cursor {
                byte_offset: usize::try_from(offset)
                    .ok()
                    .and_then(|o| utf16_to_byte(&p.sql, o))
                    .ok_or_else(|| RpcError::invalid_params("cursorOffset is outside the text"))?,
            },
        };
        let execution = self.core()?.engine.prepare_confirmed_query(
            &SessionId::from(p.session_id),
            &p.sql,
            target,
            p.confirm_destructive == Some(true) && p.destructive_confirmed != Some(true),
        )?;
        let accepted = execution.accepted();
        let statements = text_ranges(&p.sql, accepted.statements.iter().cloned())?;
        let statement_range = wire::TextRange {
            start: statements.first().map_or(0, |r| r.start),
            end: statements.last().map_or(0, |r| r.end),
        };
        let response = to_value(&wire::ExecuteResult {
            query_id: accepted.query_id.to_string(),
            statement_range,
            statements,
        })?;
        Ok((response, execution))
    }

    async fn prepare_browse_table(
        &self,
        params: Option<Value>,
    ) -> Result<(Value, PreparedExecution), RpcError> {
        let p: wire::BrowseTableParams = parse(params)?;
        let session_id = SessionId::from(p.session_id);
        let core = self.core()?;
        let dialect = core.engine.session_dialect(&session_id)?;
        let pk_columns = core
            .engine
            .describe_table(&session_id, p.path.clone())
            .await
            .ok()
            .map(|desc| desc.primary_key);
        let spec = dbcore_sql::BrowseTableSpec {
            path: p.path,
            filters: p
                .filters
                .unwrap_or_default()
                .into_iter()
                .map(|f| dbcore_sql::BrowseFilter {
                    column: f.column,
                    op: match f.operator {
                        wire::FilterOperator::Eq => dbcore_sql::BrowseFilterOp::Eq,
                        wire::FilterOperator::Neq => dbcore_sql::BrowseFilterOp::Neq,
                        wire::FilterOperator::Lt => dbcore_sql::BrowseFilterOp::Lt,
                        wire::FilterOperator::Lte => dbcore_sql::BrowseFilterOp::Lte,
                        wire::FilterOperator::Gt => dbcore_sql::BrowseFilterOp::Gt,
                        wire::FilterOperator::Gte => dbcore_sql::BrowseFilterOp::Gte,
                        wire::FilterOperator::Like => dbcore_sql::BrowseFilterOp::Like,
                        wire::FilterOperator::Ilike => dbcore_sql::BrowseFilterOp::Ilike,
                        wire::FilterOperator::IsNull => dbcore_sql::BrowseFilterOp::IsNull,
                        wire::FilterOperator::IsNotNull => dbcore_sql::BrowseFilterOp::IsNotNull,
                        wire::FilterOperator::In => dbcore_sql::BrowseFilterOp::In,
                    },
                    value: f.value,
                })
                .collect(),
            raw_where: p.raw_where,
            sort: p
                .sort
                .unwrap_or_default()
                .into_iter()
                .map(|s| dbcore_sql::BrowseSort {
                    column: s.column,
                    descending: s.descending,
                })
                .collect(),
            limit: p.limit,
            offset: p.offset,
        };
        let sql =
            dbcore_sql::build_browse_table_sql(&spec, dialect).map_err(RpcError::invalid_params)?;
        let execution = core
            .engine
            .prepare_browse_query(&session_id, &sql, pk_columns)?;
        let response = to_value(&wire::BrowseTableResult {
            query_id: execution.accepted().query_id.to_string(),
            sql,
        })?;
        Ok((response, execution))
    }

    async fn build_edit_plan(
        &self,
        session_id: &SessionId,
        path: &[String],
        edits: Vec<wire::TableEdit>,
    ) -> Result<dbcore_sql::TableEditsPlan, RpcError> {
        let core = self.core()?;
        let dialect = core.engine.session_dialect(session_id)?;
        let desc = core
            .engine
            .describe_table(session_id, path.to_vec())
            .await?;
        if desc.is_view {
            return Err(RpcError::invalid_params(
                "views are read-only and cannot be edited inline",
            ));
        }
        let col_types: HashMap<String, String> = desc
            .columns
            .into_iter()
            .map(|c| (c.name, c.data_type))
            .collect();
        let ops: Vec<dbcore_sql::TableEditOperation> = edits
            .into_iter()
            .map(convert_table_edit)
            .collect::<Result<_, _>>()?;
        dbcore_sql::plan_table_edits(path, &desc.primary_key, &col_types, &ops, dialect)
            .map_err(RpcError::invalid_params)
    }

    async fn plan_table_edits(&self, params: Option<Value>) -> Result<Value, RpcError> {
        let p: wire::PlanTableEditsParams = parse(params)?;
        let session_id = SessionId::from(p.session_id);
        let plan = self.build_edit_plan(&session_id, &p.path, p.edits).await?;
        to_value(&wire::PlanTableEditsResult {
            statements: plan.statements.into_iter().map(|s| s.preview_sql).collect(),
            destructive: plan.destructive,
            summary: wire::TableEditSummary {
                inserts: plan.inserts,
                updates: plan.updates,
                deletes: plan.deletes,
            },
        })
    }

    async fn apply_table_edits(&self, params: Option<Value>) -> Result<Value, RpcError> {
        let p: wire::ApplyTableEditsParams = parse(params)?;
        let session_id = SessionId::from(p.session_id);
        let plan = self.build_edit_plan(&session_id, &p.path, p.edits).await?;
        if p.confirm_destructive == Some(true) && p.confirmed != Some(true) && plan.destructive {
            return Err(RpcError::new(
                rpc_codes::SERVER_ERROR,
                ErrorCode::ConfirmationRequired,
                "staged table edits include destructive row deletions",
            ));
        }
        let started = Instant::now();
        let batch: Vec<dbcore_domain::ParameterizedStatement> = plan
            .statements
            .into_iter()
            .map(|s| dbcore_domain::ParameterizedStatement {
                sql: s.parameterized_sql,
                params: s.params.into_iter().map(sql_value_to_cell).collect(),
                expected_rows: Some(s.expected_rows),
            })
            .collect();
        self.core()?
            .engine
            .execute_dml_batch(&session_id, batch)
            .await?;
        to_value(&wire::ApplyTableEditsResult {
            inserted: plan.inserts,
            updated: plan.updates,
            deleted: plan.deletes,
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }

    async fn describe_table(&self, params: Option<Value>) -> Result<Value, RpcError> {
        let p: wire::DescribeTableParams = parse(params)?;
        let desc = self
            .core()?
            .engine
            .describe_table(&SessionId::from(p.session_id), p.path)
            .await?;
        to_value(&wire::DescribeTableResult {
            schema: desc.schema,
            table: desc.name,
            is_view: desc.is_view,
            columns: desc
                .columns
                .into_iter()
                .map(|c| wire::TableColumnMeta {
                    name: c.name,
                    data_type: c.data_type,
                    nullable: c.nullable,
                    default_value: c.default_value,
                    is_primary_key: c.is_primary_key,
                    is_auto_increment: c.is_auto_increment,
                    comment: c.comment,
                })
                .collect(),
            primary_key: desc.primary_key,
            indexes: desc
                .indexes
                .into_iter()
                .map(|i| wire::TableIndexMeta {
                    name: i.name,
                    columns: i.columns,
                    unique: i.unique,
                    primary: i.primary,
                })
                .collect(),
            foreign_keys: desc
                .foreign_keys
                .into_iter()
                .map(|f| wire::TableForeignKeyMeta {
                    name: f.name,
                    columns: f.columns,
                    referenced_table: f.referenced_table,
                    referenced_columns: f.referenced_columns,
                    on_update: f.on_update,
                    on_delete: f.on_delete,
                })
                .collect(),
            constraints: desc
                .constraints
                .into_iter()
                .map(|c| wire::TableConstraintMeta {
                    name: c.name,
                    kind: c.kind,
                    definition: c.definition,
                })
                .collect(),
            comment: desc.comment,
            ddl: desc.ddl,
        })
    }

    fn plan_table_ddl(&self, params: Option<Value>) -> Result<Value, RpcError> {
        let p: wire::PlanTableDdlParams = parse(params)?;
        let session_id = SessionId::from(p.session_id);
        let dialect = self.core()?.engine.session_dialect(&session_id)?;
        let spec = convert_ddl_operation(p.operation);
        let plan = dbcore_sql::plan_ddl(&spec, dialect).map_err(RpcError::invalid_params)?;
        to_value(&wire::PlanTableDdlResult {
            statements: plan.statements,
            destructive: plan.destructive,
            warnings: plan.warnings,
        })
    }

    async fn fetch_rows(&self, params: Option<Value>) -> Result<Value, RpcError> {
        let p: wire::FetchRowsParams = parse(params)?;
        if p.limit > MAX_PAGE_LIMIT {
            return Err(RpcError::invalid_params(format!(
                "limit {} exceeds the maximum page size of {MAX_PAGE_LIMIT}",
                p.limit
            )));
        }
        let limit = usize::try_from(p.limit).unwrap_or(0);
        let results = self.core()?.results.clone();
        let id = ResultId::from(p.result_id);
        // Spilled chunks are read from disk; keep that off the async workers.
        let page = tokio::task::spawn_blocking(move || results.fetch_rows(&id, p.offset, limit))
            .await
            .map_err(|_| RpcError::internal("reading rows failed"))??;
        to_value(&wire::FetchRowsResult {
            rows: page
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|value| match Cell::from(value) {
                            Cell::Truncated(text) if p.structured_previews != Some(true) => {
                                Cell::Text(text.preview)
                            }
                            cell => cell,
                        })
                        .collect()
                })
                .collect(),
            total_known: page.total_known,
            complete: page.complete,
            truncated: page.truncated,
        })
    }
}

fn text_ranges(
    sql: &str,
    ranges: impl Iterator<Item = Range<usize>>,
) -> Result<Vec<wire::TextRange>, RpcError> {
    // Statement ranges are ascending, so one pass converts them all.
    let bytes: Vec<_> = ranges.flat_map(|range| [range.start, range.end]).collect();
    let units = bytes_to_utf16_sorted(sql, &bytes)
        .ok_or_else(|| RpcError::internal("statement range is not on a character boundary"))?;
    units
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[start, end]| {
            let offset = |value| {
                u32::try_from(value).map_err(|_| RpcError::invalid_params("SQL is too long"))
            };
            Ok(wire::TextRange {
                start: offset(start)?,
                end: offset(end)?,
            })
        })
        .collect()
}

impl Server {
    async fn fetch_cell(&self, params: Option<Value>) -> Result<Value, RpcError> {
        let p: wire::FetchCellParams = parse(params)?;
        let results = self.core()?.results.clone();
        let id = ResultId::from(p.result_id);
        let column = usize::try_from(p.column).unwrap_or(usize::MAX);
        let value = tokio::task::spawn_blocking(move || results.fetch_cell(&id, p.row, column))
            .await
            .map_err(|_| RpcError::internal("reading the cell failed"))??;
        to_value(&wire::FetchCellResult {
            cell: wire::FullCell::from(&value),
        })
    }

    fn handle_import_data(self: &Arc<Self>, id: Value, params: Option<Value>) {
        let parsed: Result<(wire::ImportDataParams, &Core), RpcError> = (|| {
            let p: wire::ImportDataParams = parse(params)?;
            let core = self.core()?;
            Ok((p, core))
        })();
        let (p, core) = match parsed {
            Ok(v) => v,
            Err(err) => {
                self.out.respond(id, Err(err));
                return;
            }
        };

        let active_job = match core.jobs.start(p.profile_id.clone()) {
            Ok(job) => job,
            Err(err) => {
                self.out.respond(id, Err(err));
                return;
            }
        };
        let job_id = active_job.id().to_owned();
        let response = to_value(&wire::StartJobResult {
            job_id: job_id.clone(),
        });
        self.out.respond(id, response);

        let engine = core.engine.clone();
        let out = self.out.clone();
        tokio::spawn(async move {
            let emit_out = out.clone();
            let emit_id = job_id.clone();
            crate::import::run_import_job(engine, p, active_job, move |event| {
                emit_out.emit_job_event(&emit_id, event);
            })
            .await;
        });
    }

    async fn handle_start_backup(self: &Arc<Self>, id: Value, params: Option<Value>) {
        // Parse errors can echo field values, so never include serde's message.
        let p: wire::StartBackupParams = match params
            .ok_or(())
            .and_then(|v| serde_json::from_value(v).map_err(|_| ()))
            .map_err(|()| RpcError::invalid_params("invalid db/startBackup params"))
        {
            Ok(p) => p,
            Err(err) => {
                self.out.respond(id, Err(err));
                return;
            }
        };

        let core = match self.core() {
            Ok(core) => core,
            Err(err) => {
                self.out.respond(id, Err(err));
                return;
            }
        };

        let mut config = convert::connect_config(p.config);
        match config {
            dbcore_domain::ConnectConfig::Sqlite(sqlite_cfg) => {
                #[cfg(feature = "sqlite")]
                {
                    let active_job = match core.jobs.start(p.profile_id.clone()) {
                        Ok(job) => job,
                        Err(err) => {
                            self.out.respond(id, Err(err));
                            return;
                        }
                    };
                    let job_id = active_job.id().to_owned();
                    let response = to_value(&wire::StartJobResult {
                        job_id: job_id.clone(),
                    });
                    self.out.respond(id, response);

                    let out = self.out.clone();
                    let source_path = sqlite_cfg.path;
                    let target_path = PathBuf::from(p.target_path);
                    tokio::spawn(async move {
                        out.emit_job_event(
                            &job_id,
                            wire::JobEvent::Started {
                                job_kind: wire::JobKind::Backup,
                                message: Some("Starting online SQLite backup…".into()),
                            },
                        );
                        let cancel_flag = active_job.cancel_flag();
                        let progress_out = out.clone();
                        let progress_id = job_id.clone();
                        let throttle =
                            Arc::new(Mutex::new(crate::jobs::ProgressThrottle::default()));
                        let outcome = dbcore_driver_sqlite::run_sqlite_backup(
                            source_path,
                            target_path,
                            cancel_flag,
                            move |progress| {
                                let should = throttle
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .should_emit(false);
                                if should {
                                    let msg = progress.warning.or_else(|| {
                                        Some(format!(
                                            "Copied {} of {} pages…",
                                            progress.completed_pages, progress.total_pages
                                        ))
                                    });
                                    progress_out.emit_job_event(
                                        &progress_id,
                                        wire::JobEvent::Progress {
                                            completed: progress.completed_pages,
                                            total: Some(progress.total_pages),
                                            unit: "pages".into(),
                                            message: msg,
                                        },
                                    );
                                }
                            },
                        )
                        .await;
                        match outcome {
                            Ok(done) => {
                                let mut message = format!(
                                    "SQLite backup saved ({} bytes, {} pages)",
                                    done.bytes_written, done.total_pages
                                );
                                if let Some(warning) = done.warning {
                                    message.push_str(" — ");
                                    message.push_str(&warning);
                                }
                                out.emit_job_event(
                                    &job_id,
                                    wire::JobEvent::Finished {
                                        rows_processed: None,
                                        bytes_written: Some(done.bytes_written),
                                        target_path: Some(
                                            done.target_path.to_string_lossy().into_owned(),
                                        ),
                                        message: Some(message),
                                    },
                                );
                            }
                            Err(err) if err.code == dbcore_domain::ErrorCode::Cancelled => {
                                out.emit_job_event(
                                    &job_id,
                                    wire::JobEvent::Cancelled {
                                        message: Some("SQLite backup cancelled".into()),
                                    },
                                );
                            }
                            Err(err) => {
                                out.emit_job_event(
                                    &job_id,
                                    wire::JobEvent::Failed {
                                        error: wire::QueryError::from(&err),
                                    },
                                );
                            }
                        }
                        drop(active_job);
                    });
                }
                #[cfg(not(feature = "sqlite"))]
                {
                    let _ = sqlite_cfg;
                    self.out.respond(
                        id,
                        Err(RpcError::invalid_params(
                            "SQLite backup is unavailable because this core was built without the sqlite feature",
                        )),
                    );
                }
            }
            dbcore_domain::ConnectConfig::Postgres(_) => {
                let tunnel = match p.ssh {
                    Some(ssh) => match crate::ssh::open(
                        &mut config,
                        ssh,
                        p.ssh_secret,
                        p.approved_ssh_fingerprint,
                        core.known_hosts.clone(),
                    )
                    .await
                    {
                        Ok(tunnel) => Some(tunnel),
                        Err(err) => {
                            self.out.respond(id, Err(err));
                            return;
                        }
                    },
                    None => None,
                };
                let dbcore_domain::ConnectConfig::Postgres(pg_cfg) = config else {
                    self.out
                        .respond(id, Err(RpcError::internal("unexpected driver config")));
                    return;
                };
                let active_job = match core.jobs.start(p.profile_id.clone()) {
                    Ok(job) => job,
                    Err(err) => {
                        self.out.respond(id, Err(err));
                        return;
                    }
                };
                let job_id = active_job.id().to_owned();
                let response = to_value(&wire::StartJobResult {
                    job_id: job_id.clone(),
                });
                self.out.respond(id, response);

                let out = self.out.clone();
                let req = crate::pg_backup::PgDumpRequest {
                    config: pg_cfg,
                    secret: p.secret,
                    target_path: PathBuf::from(p.target_path),
                    pgpass_dir: core.pgpass_dir.clone(),
                    _tunnel: tunnel,
                };
                tokio::spawn(async move {
                    let emit_out = out.clone();
                    let emit_id = job_id.clone();
                    crate::pg_backup::run_pg_dump_job(req, active_job, move |event| {
                        emit_out.emit_job_event(&emit_id, event);
                    })
                    .await;
                });
            }
            dbcore_domain::ConnectConfig::Mysql(_) => {
                self.out.respond(
                    id,
                    Err(RpcError::invalid_params(
                        "MySQL/MariaDB backup is not yet supported in this release; use SQLite or PostgreSQL backup, or export query results",
                    )),
                );
            }
        }
    }

    async fn handle_start_restore(self: &Arc<Self>, id: Value, params: Option<Value>) {
        let p: wire::StartRestoreParams = match params
            .ok_or(())
            .and_then(|v| serde_json::from_value(v).map_err(|_| ()))
            .map_err(|()| RpcError::invalid_params("invalid db/startRestore params"))
        {
            Ok(p) => p,
            Err(err) => {
                self.out.respond(id, Err(err));
                return;
            }
        };

        if !p.confirmed {
            self.out.respond(
                id,
                Err(RpcError::new(
                    rpc_codes::SERVER_ERROR,
                    ErrorCode::ConfirmationRequired,
                    "database restore is destructive and requires explicit confirmation",
                )),
            );
            return;
        }

        let core = match self.core() {
            Ok(core) => core,
            Err(err) => {
                self.out.respond(id, Err(err));
                return;
            }
        };

        let mut config = convert::connect_config(p.config);
        match config {
            dbcore_domain::ConnectConfig::Postgres(ref pg_cfg) => {
                if pg_cfg.read_only {
                    self.out.respond(
                        id,
                        Err(RpcError::invalid_params(
                            "cannot restore into a read-only connection profile",
                        )),
                    );
                    return;
                }
                let tunnel = match p.ssh {
                    Some(ssh) => match crate::ssh::open(
                        &mut config,
                        ssh,
                        p.ssh_secret,
                        p.approved_ssh_fingerprint,
                        core.known_hosts.clone(),
                    )
                    .await
                    {
                        Ok(tunnel) => Some(tunnel),
                        Err(err) => {
                            self.out.respond(id, Err(err));
                            return;
                        }
                    },
                    None => None,
                };
                let dbcore_domain::ConnectConfig::Postgres(pg_cfg) = config else {
                    self.out
                        .respond(id, Err(RpcError::internal("unexpected driver config")));
                    return;
                };
                let active_job = match core.jobs.start(p.profile_id.clone()) {
                    Ok(job) => job,
                    Err(err) => {
                        self.out.respond(id, Err(err));
                        return;
                    }
                };
                let job_id = active_job.id().to_owned();
                let response = to_value(&wire::StartJobResult {
                    job_id: job_id.clone(),
                });
                self.out.respond(id, response);

                let out = self.out.clone();
                let req = crate::pg_backup::PgRestoreRequest {
                    config: pg_cfg,
                    secret: p.secret,
                    source_path: PathBuf::from(p.source_path),
                    pgpass_dir: core.pgpass_dir.clone(),
                    _tunnel: tunnel,
                };
                tokio::spawn(async move {
                    let emit_out = out.clone();
                    let emit_id = job_id.clone();
                    crate::pg_backup::run_pg_restore_job(req, active_job, move |event| {
                        emit_out.emit_job_event(&emit_id, event);
                    })
                    .await;
                });
            }
            dbcore_domain::ConnectConfig::Sqlite(_) => {
                self.out.respond(
                    id,
                    Err(RpcError::invalid_params(
                        "SQLite backups are self-contained database files; open the backup file as a connection or copy it over the original while disconnected",
                    )),
                );
            }
            dbcore_domain::ConnectConfig::Mysql(_) => {
                self.out.respond(
                    id,
                    Err(RpcError::invalid_params(
                        "MySQL/MariaDB restore is not yet supported in this release",
                    )),
                );
            }
        }
    }
}

fn parse<T: DeserializeOwned>(params: Option<Value>) -> Result<T, RpcError> {
    serde_json::from_value(params.unwrap_or(Value::Null))
        .map_err(|err| RpcError::invalid_params(format!("invalid params: {err}")))
}

fn convert_table_edit(edit: wire::TableEdit) -> Result<dbcore_sql::TableEditOperation, RpcError> {
    let pairs = |items: Vec<wire::ColumnValuePair>| -> Result<Vec<(String, dbcore_sql::SqlValue)>, RpcError> {
        items
            .into_iter()
            .map(|p| Ok((p.column, convert_edit_value(p.value)?)))
            .collect()
    };
    match edit {
        wire::TableEdit::Insert { values } => Ok(dbcore_sql::TableEditOperation::Insert {
            values: pairs(values)?,
        }),
        wire::TableEdit::Update {
            primary_key,
            changes,
        } => Ok(dbcore_sql::TableEditOperation::Update {
            primary_key: pairs(primary_key)?,
            changes: pairs(changes)?,
        }),
        wire::TableEdit::Delete { primary_key } => Ok(dbcore_sql::TableEditOperation::Delete {
            primary_key: pairs(primary_key)?,
        }),
    }
}

fn convert_edit_value(value: wire::EditValue) -> Result<dbcore_sql::SqlValue, RpcError> {
    match value {
        wire::EditValue::Null => Ok(dbcore_sql::SqlValue::Null),
        wire::EditValue::Bool { value } => Ok(dbcore_sql::SqlValue::Bool(value)),
        wire::EditValue::Int { value } => value
            .trim()
            .parse::<i64>()
            .map(dbcore_sql::SqlValue::Int)
            .map_err(|_| RpcError::invalid_params(format!("invalid 64-bit integer: {value}"))),
        wire::EditValue::Float { value } => Ok(dbcore_sql::SqlValue::Float(value)),
        wire::EditValue::Decimal { value } => Ok(dbcore_sql::SqlValue::Decimal(value)),
        wire::EditValue::Text { value } => Ok(dbcore_sql::SqlValue::Text(value)),
        wire::EditValue::Json { value } => Ok(dbcore_sql::SqlValue::Json(value)),
        wire::EditValue::BytesHex { value } => decode_hex(&value).map(dbcore_sql::SqlValue::Bytes),
    }
}

fn decode_hex(input: &str) -> Result<Vec<u8>, RpcError> {
    let clean = input.trim().strip_prefix("0x").unwrap_or(input.trim());
    if !clean.len().is_multiple_of(2) {
        return Err(RpcError::invalid_params("hex bytes must have even length"));
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    for chunk in clean.as_bytes().as_chunks::<2>().0 {
        let text = std::str::from_utf8(chunk)
            .map_err(|_| RpcError::invalid_params("invalid hex string"))?;
        let byte = u8::from_str_radix(text, 16)
            .map_err(|_| RpcError::invalid_params("invalid hex byte"))?;
        out.push(byte);
    }
    Ok(out)
}

fn sql_value_to_cell(value: dbcore_sql::SqlValue) -> dbcore_domain::CellValue {
    match value {
        dbcore_sql::SqlValue::Null => dbcore_domain::CellValue::Null,
        dbcore_sql::SqlValue::Bool(b) => dbcore_domain::CellValue::Bool(b),
        dbcore_sql::SqlValue::Int(i) => dbcore_domain::CellValue::Int(i),
        dbcore_sql::SqlValue::Float(f) => dbcore_domain::CellValue::Float(f),
        dbcore_sql::SqlValue::Decimal(s) => dbcore_domain::CellValue::Decimal(s),
        dbcore_sql::SqlValue::Text(s) => dbcore_domain::CellValue::Text(s),
        dbcore_sql::SqlValue::Json(s) => dbcore_domain::CellValue::Json(s),
        dbcore_sql::SqlValue::Bytes(b) => dbcore_domain::CellValue::Bytes(b),
    }
}

fn convert_ddl_col(col: wire::DdlColumnSpec) -> dbcore_sql::DdlColumn {
    dbcore_sql::DdlColumn {
        name: col.name,
        data_type: col.data_type,
        nullable: col.nullable,
        default_value: col.default_value,
        primary_key: col.primary_key,
        auto_increment: col.auto_increment,
    }
}

fn convert_ddl_idx(idx: wire::DdlIndexSpec) -> dbcore_sql::DdlIndex {
    dbcore_sql::DdlIndex {
        name: idx.name,
        columns: idx.columns,
        unique: idx.unique,
    }
}

fn convert_ddl_fk(fk: wire::DdlForeignKeySpec) -> dbcore_sql::DdlForeignKey {
    dbcore_sql::DdlForeignKey {
        name: fk.name,
        columns: fk.columns,
        referenced_table: fk.referenced_table,
        referenced_columns: fk.referenced_columns,
        on_update: fk.on_update,
        on_delete: fk.on_delete,
    }
}

fn convert_ddl_operation(op: wire::DdlOperation) -> dbcore_sql::DdlOperationSpec {
    match op {
        wire::DdlOperation::CreateTable {
            schema,
            name,
            columns,
            primary_key,
            indexes,
            foreign_keys,
        } => dbcore_sql::DdlOperationSpec::CreateTable {
            schema,
            name,
            columns: columns.into_iter().map(convert_ddl_col).collect(),
            primary_key,
            indexes: indexes.into_iter().map(convert_ddl_idx).collect(),
            foreign_keys: foreign_keys.into_iter().map(convert_ddl_fk).collect(),
        },
        wire::DdlOperation::AlterTable { path, changes } => {
            dbcore_sql::DdlOperationSpec::AlterTable {
                path,
                changes: changes
                    .into_iter()
                    .map(|c| match c {
                        wire::AlterTableOp::AddColumn { column } => {
                            dbcore_sql::AlterTableChange::AddColumn(convert_ddl_col(column))
                        }
                        wire::AlterTableOp::DropColumn { name } => {
                            dbcore_sql::AlterTableChange::DropColumn { name }
                        }
                        wire::AlterTableOp::RenameColumn { from, to } => {
                            dbcore_sql::AlterTableChange::RenameColumn { from, to }
                        }
                        wire::AlterTableOp::AlterColumn {
                            name,
                            data_type,
                            nullable,
                            default_value,
                        } => dbcore_sql::AlterTableChange::AlterColumn {
                            name,
                            data_type,
                            nullable,
                            default_value,
                        },
                        wire::AlterTableOp::AddIndex { index } => {
                            dbcore_sql::AlterTableChange::AddIndex(convert_ddl_idx(index))
                        }
                        wire::AlterTableOp::DropIndex { name } => {
                            dbcore_sql::AlterTableChange::DropIndex { name }
                        }
                        wire::AlterTableOp::AddForeignKey { foreign_key } => {
                            dbcore_sql::AlterTableChange::AddForeignKey(convert_ddl_fk(foreign_key))
                        }
                        wire::AlterTableOp::DropForeignKey { name } => {
                            dbcore_sql::AlterTableChange::DropForeignKey { name }
                        }
                    })
                    .collect(),
            }
        }
        wire::DdlOperation::RenameTable { path, new_name } => {
            dbcore_sql::DdlOperationSpec::RenameTable { path, new_name }
        }
        wire::DdlOperation::TruncateTable { path } => {
            dbcore_sql::DdlOperationSpec::TruncateTable { path }
        }
        wire::DdlOperation::DropTable { path, if_exists } => {
            dbcore_sql::DdlOperationSpec::DropTable { path, if_exists }
        }
        wire::DdlOperation::DropView { path, if_exists } => {
            dbcore_sql::DdlOperationSpec::DropView { path, if_exists }
        }
        wire::DdlOperation::CreateDatabase { name } => {
            dbcore_sql::DdlOperationSpec::CreateDatabase { name }
        }
        wire::DdlOperation::DropDatabase { name, if_exists } => {
            dbcore_sql::DdlOperationSpec::DropDatabase { name, if_exists }
        }
        wire::DdlOperation::CreateSchema { name } => {
            dbcore_sql::DdlOperationSpec::CreateSchema { name }
        }
        wire::DdlOperation::DropSchema { name, if_exists } => {
            dbcore_sql::DdlOperationSpec::DropSchema { name, if_exists }
        }
    }
}

fn to_value<T: Serialize>(value: &T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|_| RpcError::internal("failed to encode the result"))
}

/// Engine and store settings from the client's initialization options.
fn configs(options: &wire::InitializationOptions) -> (EngineConfig, StoreConfig) {
    let mut engine = EngineConfig::default();
    if let Some(max_rows) = options.max_rows.filter(|n| *n > 0) {
        engine.max_rows = max_rows;
    }
    let mut store = StoreConfig {
        chunk_rows: engine.chunk_rows,
        ..StoreConfig::default()
    };
    if let Some(mb) = options.max_memory_mb.filter(|n| *n > 0) {
        store.max_memory_bytes = usize::try_from(mb)
            .ok()
            .and_then(|mb| mb.checked_mul(1024 * 1024))
            .unwrap_or(usize::MAX);
    }
    if let Some(path) = options
        .global_storage_path
        .as_deref()
        .filter(|p| !p.is_empty())
    {
        store.spill_root = PathBuf::from(path).join("spill");
    }
    (engine, store)
}
