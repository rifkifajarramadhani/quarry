//! MySQL and MariaDB adapter with typed streaming over the binary protocol.

mod decode;
mod metadata;

use std::{
    fmt,
    sync::Arc,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use async_trait::async_trait;
use dbcore_domain::{
    CancelHandle, Capabilities, ColumnMeta, ConnectConfig, Credentials, DatabaseDriver,
    DbConnection, DbError, DriverKind, ErrorCode, ExecSummary, IntrospectQuery, Notice,
    NoticeSeverity, RowSink, SchemaNode, Statement, TlsMode,
};
use mysql_async::{
    ClientIdentity, Conn, DriverError, Error, IoError, Opts, OptsBuilder, SslOpts,
    prelude::Queryable,
};
use tokio::sync::Mutex;

const DEADLINE: Duration = Duration::from_secs(15);

#[derive(Debug, Default)]
pub struct MysqlDriver;

#[async_trait]
impl DatabaseDriver for MysqlDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Mysql
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            cancel: true,
            transactions: true,
            introspection: true,
            ..Capabilities::default()
        }
    }

    async fn connect(
        &self,
        config: &ConnectConfig,
        credentials: Credentials,
    ) -> Result<Box<dyn DbConnection>, DbError> {
        let ConnectConfig::Mysql(config) = config else {
            return Err(DbError::internal("expected a MySQL profile"));
        };
        let base = OptsBuilder::default()
            .ip_or_hostname(config.host.clone())
            .tcp_port(config.port)
            .user(Some(config.user.clone()))
            .pass(credentials.password().map(str::to_owned))
            .db_name(config.database.clone())
            .prefer_socket(false);
        let tls = &config.tls;
        let mut ssl = SslOpts::default()
            .with_danger_accept_invalid_certs(matches!(
                tls.mode,
                TlsMode::Prefer | TlsMode::Require
            ))
            .with_danger_skip_domain_validation(tls.mode != TlsMode::VerifyFull);
        if let Some(path) = &tls.ca_file {
            ssl = ssl
                .with_root_certs(vec![path.clone().into()])
                .with_disable_built_in_roots(true);
        }
        if tls.ca_file.is_none() && matches!(tls.mode, TlsMode::VerifyCa | TlsMode::VerifyFull) {
            let roots = tokio::task::spawn_blocking(|| {
                let mut usable = rustls::RootCertStore::empty();
                rustls_native_certs::load_native_certs()
                    .certs
                    .into_iter()
                    .filter_map(|cert| usable.add(cert.clone()).ok().map(|()| cert.to_vec().into()))
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|_| {
                DbError::new(
                    ErrorCode::Tls,
                    "Could not load the operating system trust store",
                )
            })?;
            if roots.is_empty() {
                return Err(DbError::new(
                    ErrorCode::Tls,
                    "The operating system trust store is empty",
                ));
            }
            ssl = ssl.with_root_certs(roots).with_disable_built_in_roots(true);
        }
        match (&tls.client_cert_file, &tls.client_key_file) {
            (Some(cert), Some(key)) => {
                ssl = ssl.with_client_identity(Some(ClientIdentity::new(
                    cert.clone().into(),
                    key.clone().into(),
                )));
            }
            (None, None) => {}
            _ => {
                return Err(DbError::new(
                    ErrorCode::Tls,
                    "client TLS requires both a certificate and a key",
                ));
            }
        }
        let secure = base
            .clone()
            .ssl_opts((tls.mode != TlsMode::Disable).then_some(ssl));
        let (conn, opts) = tokio::time::timeout(DEADLINE, async {
            match Conn::new(secure.clone()).await {
                Ok(conn) => Ok((conn, secure.into())),
                Err(Error::Driver(DriverError::NoClientSslFlagFromServer))
                    if tls.mode == TlsMode::Prefer =>
                {
                    let conn = Conn::new(base.clone()).await?;
                    Ok((conn, base.into()))
                }
                Err(error) => Err(error),
            }
        })
        .await
        .map_err(|_| DbError::new(ErrorCode::Timeout, "MySQL connection timed out"))?
        .map_err(|error| map_error(error, false))?;
        Ok(Box::new(MysqlConnection {
            conn: Some(conn),
            opts,
            pending: None,
        }))
    }
}

struct MysqlConnection {
    conn: Option<Conn>,
    opts: Opts,
    pending: Option<Arc<MysqlCancelHandle>>,
}

impl fmt::Debug for MysqlConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MysqlConnection").finish_non_exhaustive()
    }
}

#[derive(PartialEq, Eq)]
enum CancelState {
    Pending,
    Running,
    Cancelled,
    Finished,
}

struct MysqlCancelHandle {
    opts: Opts,
    id: u32,
    state: Mutex<CancelState>,
    finished: AtomicBool,
}

#[async_trait]
impl CancelHandle for MysqlCancelHandle {
    async fn cancel(&self) -> Result<(), DbError> {
        let mut state = self.state.lock().await;
        match *state {
            CancelState::Pending => *state = CancelState::Cancelled,
            CancelState::Running => {
                self.interrupt(true).await?;
                *state = CancelState::Cancelled;
            }
            CancelState::Cancelled | CancelState::Finished => {}
        }
        Ok(())
    }
}

impl MysqlCancelHandle {
    async fn interrupt(&self, wait_until_running: bool) -> Result<(), DbError> {
        tokio::time::timeout(DEADLINE, async {
            let opts = OptsBuilder::from_opts(self.opts.clone()).db_name(None::<String>);
            let mut control = Conn::new(opts).await?;
            if wait_until_running {
                // A successful KILL on an idle session does nothing. Wait for
                // the server to start executing, or for execution to finish.
                while !self.finished.load(Ordering::Acquire) {
                    let command = control
                        .exec_first::<String, _, _>(
                            "SELECT COMMAND FROM information_schema.PROCESSLIST WHERE ID = ?",
                            (self.id,),
                        )
                        .await?;
                    if command.as_deref() == Some("Execute") {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                if self.finished.load(Ordering::Acquire) {
                    return Ok(());
                }
            }
            control.query_drop(format!("KILL QUERY {}", self.id)).await
        })
        .await
        .map_err(|_| DbError::new(ErrorCode::Timeout, "MySQL cancellation timed out"))?
        .map_err(|error| map_error(error, false))
    }
}

#[async_trait]
impl DbConnection for MysqlConnection {
    fn cancel_handle(&mut self) -> Arc<dyn CancelHandle> {
        let handle = self.new_cancel_handle();
        self.pending = Some(handle.clone());
        handle
    }

    fn server_version(&self) -> String {
        self.conn.as_ref().map_or_else(String::new, |conn| {
            let (major, minor, patch) = conn.server_version();
            format!("{major}.{minor}.{patch}")
        })
    }

    async fn execute_query(
        &mut self,
        statement: &Statement,
        sink: &mut dyn RowSink,
    ) -> Result<ExecSummary, DbError> {
        let cancel = self
            .pending
            .take()
            .unwrap_or_else(|| self.new_cancel_handle());
        let conn = self.conn.as_mut().ok_or_else(lost_connection)?;
        if *cancel.state.lock().await == CancelState::Cancelled {
            return Err(DbError::cancelled());
        }
        let prepared = conn
            .prep(&statement.sql)
            .await
            .map_err(|error| map_error(error, true))?;
        {
            let mut state = cancel.state.lock().await;
            if *state == CancelState::Cancelled {
                return Err(DbError::cancelled());
            }
            *state = CancelState::Running;
        }
        let (outcome, reusable) = run(conn, &prepared, sink, &cancel).await;
        cancel.finished.store(true, Ordering::Release);
        // Wait for a concurrent KILL to finish before the next statement starts.
        *cancel.state.lock().await = CancelState::Finished;
        if !reusable {
            self.conn.take();
        }
        outcome
    }

    async fn introspect(&mut self, query: IntrospectQuery) -> Result<Vec<SchemaNode>, DbError> {
        let conn = self.conn.as_mut().ok_or_else(lost_connection)?;
        match tokio::time::timeout(DEADLINE, metadata::introspect(conn, &query.path)).await {
            Ok(result) => result.map_err(|error| map_error(error, true)),
            Err(_) => {
                self.conn.take();
                Err(DbError::new(
                    ErrorCode::Timeout,
                    "MySQL introspection timed out",
                ))
            }
        }
    }

    async fn ping(&mut self) -> Result<(), DbError> {
        self.conn
            .as_mut()
            .ok_or_else(lost_connection)?
            .ping()
            .await
            .map_err(|error| map_error(error, true))
    }
}

impl MysqlConnection {
    fn new_cancel_handle(&self) -> Arc<MysqlCancelHandle> {
        Arc::new(MysqlCancelHandle {
            opts: self.opts.clone(),
            id: self.conn.as_ref().map_or(0, Conn::id),
            state: Mutex::new(CancelState::Pending),
            finished: AtomicBool::new(false),
        })
    }
}

async fn run(
    conn: &mut Conn,
    prepared: &mysql_async::Statement,
    sink: &mut dyn RowSink,
    cancel: &MysqlCancelHandle,
) -> (Result<ExecSummary, DbError>, bool) {
    let mut result = match conn.exec_iter(prepared, ()).await {
        Ok(result) => result,
        Err(error) => return failure(error),
    };
    let columns = result.columns();
    let returns_rows = columns.is_some();
    let rows_affected = (!returns_rows).then(|| result.affected_rows());
    let mut rows_returned = 0;
    if let Some(columns) = columns {
        let meta = columns
            .iter()
            .map(|column| ColumnMeta::new(column.name_str(), Some(decode::type_name(column))))
            .collect();
        let mut stopped = sink.columns(meta).await.err();
        while stopped.is_none() {
            match result.next().await {
                Ok(Some(row)) => {
                    stopped = sink
                        .row(
                            row.unwrap()
                                .into_iter()
                                .zip(columns.iter())
                                .map(|(value, column)| decode::decode(value, column))
                                .collect(),
                        )
                        .await
                        .err();
                    rows_returned += u64::from(stopped.is_none());
                }
                Ok(None) => break,
                Err(error) => return failure(error),
            }
        }
        if let Some(error) = stopped {
            // Release a concurrent public cancellation which may be
            // waiting for the server while unread rows are buffered.
            cancel.finished.store(true, Ordering::Release);
            let reusable = if cancel.interrupt(false).await.is_ok() {
                match result.drop_result().await {
                    Ok(()) => true,
                    Err(error) => !error.is_fatal(),
                }
            } else {
                false
            };
            return (Err(error.into()), reusable);
        }
    }
    let warnings = result.warnings();
    if let Err(error) = result.drop_result().await {
        return failure(error);
    }
    if warnings > 0 {
        sink.notice(Notice::new(
            NoticeSeverity::Warning,
            format!("MySQL reported {warnings} warnings. Run SHOW WARNINGS for details."),
        ));
    }
    (
        Ok(ExecSummary {
            rows_returned,
            rows_affected,
            returns_rows,
        }),
        true,
    )
}

fn failure(error: Error) -> (Result<ExecSummary, DbError>, bool) {
    let reusable = !error.is_fatal();
    (Err(map_error(error, true)), reusable)
}

fn lost_connection() -> DbError {
    DbError::session_lost("MySQL connection is closed")
}

fn map_error(error: Error, connected: bool) -> DbError {
    match error {
        Error::Server(error) => {
            let (code, message) = match error.code {
                1045 | 1698 => (ErrorCode::AuthFailed, "MySQL authentication failed"),
                1317 | 1927 => (ErrorCode::Cancelled, "MySQL query interrupted"),
                _ => (ErrorCode::SqlError, "MySQL rejected the statement"),
            };
            DbError {
                sqlstate: Some(error.state),
                ..DbError::new(code, format!("{message} (server error {})", error.code))
            }
        }
        Error::Io(IoError::Io(error))
            if error
                .get_ref()
                .is_some_and(|cause| cause.is::<rustls::Error>()) =>
        {
            DbError::new(ErrorCode::Tls, "MySQL TLS negotiation failed")
        }
        Error::Io(IoError::Tls(_))
        | Error::Driver(DriverError::NoClientSslFlagFromServer | DriverError::NoKeyFound) => {
            DbError::new(ErrorCode::Tls, "MySQL TLS negotiation failed")
        }
        Error::Driver(DriverError::StmtParamsMismatch { .. }) => DbError::sql(
            "Query parameters are unsupported in editor statements",
            None,
        ),
        _ if connected => lost_connection(),
        _ => DbError::new(ErrorCode::Network, "Could not open MySQL connection"),
    }
}
