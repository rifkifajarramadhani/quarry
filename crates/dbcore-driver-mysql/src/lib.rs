//! MySQL and MariaDB adapter with typed streaming over the binary protocol.

mod decode;
mod metadata;

use std::{
    fmt,
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, OnceLock},
    time::Duration,
};

use async_trait::async_trait;
use dbcore_domain::{
    CancelHandle, Capabilities, CellValue, ColumnMeta, ConnectConfig, Credentials, DatabaseDriver,
    DbConnection, DbError, DriverKind, ErrorCode, ExecSummary, IntrospectQuery, Notice,
    NoticeSeverity, ParameterizedStatement, RowSink, SchemaNode, Statement, TableDescription,
    TlsMode,
};
use mysql_async::{
    ClientIdentity, Conn, DriverError, Error, IoError, Opts, OptsBuilder, Params, QueryResult,
    SslOpts, Value as MysqlValue,
    consts::StatusFlags,
    prelude::{Protocol, Queryable},
};
use tokio::sync::Mutex;

const DEADLINE: Duration = Duration::from_secs(15);
const ER_UNSUPPORTED_PS: u16 = 1295;
const ER_NO_SUCH_THREAD: u16 = 1094;

static NATIVE_ROOTS: OnceLock<Vec<Vec<u8>>> = OnceLock::new();

async fn native_root_certs() -> Result<Vec<Vec<u8>>, DbError> {
    if let Some(cached) = NATIVE_ROOTS.get() {
        return Ok(cached.clone());
    }
    let loaded = tokio::task::spawn_blocking(|| {
        let mut usable = rustls::RootCertStore::empty();
        rustls_native_certs::load_native_certs()
            .certs
            .into_iter()
            .filter_map(|cert| usable.add(cert.clone()).ok().map(|()| cert.to_vec()))
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|_| {
        DbError::new(
            ErrorCode::Tls,
            "Could not load the operating system trust store",
        )
    })?;
    if loaded.is_empty() {
        return Err(DbError::new(
            ErrorCode::Tls,
            "The operating system trust store is empty",
        ));
    }
    let _ = NATIVE_ROOTS.set(loaded.clone());
    Ok(loaded)
}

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
            editable: true,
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
        let (host, port) = config.forward_address.map_or_else(
            || (config.host.clone(), config.port),
            |address| (address.ip().to_string(), address.port()),
        );
        let base = OptsBuilder::default()
            .ip_or_hostname(host)
            .tcp_port(port)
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
        if config.forward_address.is_some() {
            ssl = ssl.with_danger_tls_hostname_override(Some(config.host.clone()));
        }
        if let Some(path) = &tls.ca_file {
            ssl = ssl
                .with_root_certs(vec![path.clone().into()])
                .with_disable_built_in_roots(true);
        }
        if tls.ca_file.is_none() && matches!(tls.mode, TlsMode::VerifyCa | TlsMode::VerifyFull) {
            let roots = native_root_certs()
                .await?
                .into_iter()
                .map(Into::into)
                .collect::<Vec<_>>();
            ssl = ssl.with_root_certs(roots).with_disable_built_in_roots(true);
        }
        if tls.mode != TlsMode::Disable {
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
        }
        let secure = base
            .clone()
            .ssl_opts((tls.mode != TlsMode::Disable).then_some(ssl));
        let (mut conn, opts, tls_active) = tokio::time::timeout(DEADLINE, async {
            match Conn::new(secure.clone()).await {
                Ok(conn) => Ok((conn, secure.into(), tls.mode != TlsMode::Disable)),
                Err(Error::Driver(DriverError::NoClientSslFlagFromServer))
                    if tls.mode == TlsMode::Prefer =>
                {
                    let conn = Conn::new(base.clone()).await?;
                    Ok((conn, base.into(), false))
                }
                Err(error) => Err(error),
            }
        })
        .await
        .map_err(|_| DbError::new(ErrorCode::Timeout, "MySQL connection timed out"))?
        .map_err(|error| map_error(error, false, credentials.password()))?;
        if config.read_only {
            conn.query_drop("SET SESSION TRANSACTION READ ONLY")
                .await
                .map_err(|error| map_error(error, true, credentials.password()))?;
        }
        Ok(Box::new(MysqlConnection {
            conn: Some(conn),
            opts,
            credentials,
            pending: None,
            tls_active,
        }))
    }
}

struct MysqlConnection {
    conn: Option<Conn>,
    opts: Opts,
    credentials: Credentials,
    pending: Option<Arc<MysqlCancelHandle>>,
    tls_active: bool,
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
    killed: AtomicBool,
}

#[async_trait]
impl CancelHandle for MysqlCancelHandle {
    async fn cancel(&self) -> Result<(), DbError> {
        let should_kill = {
            let mut state = self.state.lock().await;
            match *state {
                CancelState::Pending => {
                    *state = CancelState::Cancelled;
                    false
                }
                CancelState::Running => {
                    *state = CancelState::Cancelled;
                    true
                }
                CancelState::Cancelled | CancelState::Finished => false,
            }
        };
        // Never hold `self.state` across the control connection network I/O.
        if should_kill {
            self.interrupt(true).await?;
        }
        Ok(())
    }
}

impl MysqlCancelHandle {
    async fn interrupt(&self, wait_until_running: bool) -> Result<(), DbError> {
        if self.killed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let outcome = tokio::time::timeout(DEADLINE, async {
            let opts = OptsBuilder::from_opts(self.opts.clone()).db_name(None::<String>);
            let mut control = Conn::new(opts).await?;
            let result = async {
                if wait_until_running {
                    // A KILL on a sleeping connection does nothing. Wait until
                    // the server is actively preparing or executing a query,
                    // or until execution finishes.
                    while !self.finished.load(Ordering::Acquire) {
                        let command = control
                            .exec_first::<String, _, _>(
                                "SELECT COMMAND FROM information_schema.PROCESSLIST WHERE ID = ?",
                                (self.id,),
                            )
                            .await?;
                        if command.as_deref().is_some_and(|cmd| cmd != "Sleep") {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    if self.finished.load(Ordering::Acquire) {
                        return Ok(());
                    }
                }
                match control.query_drop(format!("KILL QUERY {}", self.id)).await {
                    // The thread already ended between polling and KILL.
                    Err(Error::Server(err)) if err.code == ER_NO_SUCH_THREAD => Ok(()),
                    other => other,
                }
            }
            .await;
            // Send COM_QUIT cleanly so MySQL does not count an aborted client.
            let _ = control.disconnect().await;
            result
        })
        .await;
        match outcome {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.killed.store(false, Ordering::SeqCst);
                Err(map_error(error, false, None))
            }
            Err(_) => {
                self.killed.store(false, Ordering::SeqCst);
                Err(DbError::new(
                    ErrorCode::Timeout,
                    "MySQL cancellation timed out",
                ))
            }
        }
    }
}

#[async_trait]
impl DbConnection for MysqlConnection {
    async fn is_transaction_open(&mut self) -> Result<Option<bool>, DbError> {
        let conn = self.conn.as_mut().ok_or_else(lost_connection)?;
        if conn.last_ok_packet().is_none() {
            // ERR packets carry no status flags. COM_PING obtains them without
            // executing SQL or implicitly starting a transaction.
            let password = self.credentials.password();
            match tokio::time::timeout(DEADLINE, conn.ping()).await {
                Ok(result) => result.map_err(|error| map_error(error, true, password))?,
                Err(_) => {
                    self.conn.take();
                    return Err(lost_connection());
                }
            }
        }
        let status = conn
            .last_ok_packet()
            .ok_or_else(lost_connection)?
            .status_flags();
        Ok(Some(status.contains(StatusFlags::SERVER_STATUS_IN_TRANS)))
    }

    fn cancel_handle(&mut self) -> Arc<dyn CancelHandle> {
        if let Some(previous) = self.pending.take() {
            previous.finished.store(true, Ordering::Release);
        }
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

    fn is_tls_active(&self) -> bool {
        self.tls_active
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
        {
            let mut state = cancel.state.lock().await;
            if *state == CancelState::Cancelled {
                return Err(DbError::cancelled());
            }
            // Mark Running before `prep` so metadata-lock waits during
            // COM_STMT_PREPARE can also be interrupted by KILL QUERY.
            *state = CancelState::Running;
        }
        let password = self.credentials.password();
        let (outcome, reusable) = match conn.prep(&statement.sql).await {
            Ok(prepared) => {
                if *cancel.state.lock().await == CancelState::Cancelled {
                    (Err(DbError::cancelled()), true)
                } else {
                    match conn.exec_iter(&prepared, ()).await {
                        Ok(result) => run_result(result, sink, &cancel, password).await,
                        Err(error) => failure(error, password),
                    }
                }
            }
            // Statements MySQL cannot prepare (SHOW WARNINGS, USE, CREATE
            // PROCEDURE, LOCK TABLES, SAVEPOINT, ...) fall back to text protocol.
            Err(Error::Server(err)) if err.code == ER_UNSUPPORTED_PS => {
                if *cancel.state.lock().await == CancelState::Cancelled {
                    (Err(DbError::cancelled()), true)
                } else {
                    match conn.query_iter(&statement.sql).await {
                        Ok(result) => run_result(result, sink, &cancel, password).await,
                        Err(error) => failure(error, password),
                    }
                }
            }
            Err(error) => failure(error, password),
        };
        cancel.finished.store(true, Ordering::Release);
        *cancel.state.lock().await = CancelState::Finished;
        if !reusable {
            self.conn.take();
        }
        outcome
    }

    async fn introspect(&mut self, query: IntrospectQuery) -> Result<Vec<SchemaNode>, DbError> {
        let IntrospectQuery::Path(path) = query else {
            return Ok(Vec::new());
        };
        let conn = self.conn.as_mut().ok_or_else(lost_connection)?;
        let password = self.credentials.password();
        match tokio::time::timeout(DEADLINE, metadata::introspect(conn, &path)).await {
            Ok(result) => result.map_err(|error| map_error(error, true, password)),
            Err(_) => {
                self.conn.take();
                Err(DbError::new(
                    ErrorCode::Timeout,
                    "MySQL introspection timed out",
                ))
            }
        }
    }

    async fn describe_table(&mut self, path: &[String]) -> Result<TableDescription, DbError> {
        let conn = self.conn.as_mut().ok_or_else(lost_connection)?;
        let password = self.credentials.password();
        match tokio::time::timeout(DEADLINE, metadata::describe_table(conn, path)).await {
            Ok(Ok(Some(description))) => Ok(description),
            Ok(Ok(None)) => Err(DbError::new(
                ErrorCode::SqlError,
                format!(
                    "table {} does not exist",
                    path.iter()
                        .map(|part| format!("`{}`", part.replace('`', "``")))
                        .collect::<Vec<_>>()
                        .join(".")
                ),
            )),
            Ok(Err(error)) => Err(map_error(error, true, password)),
            Err(_) => {
                self.conn.take();
                Err(DbError::new(
                    ErrorCode::Timeout,
                    "MySQL table description timed out",
                ))
            }
        }
    }

    async fn execute_parameterized(
        &mut self,
        statement: &ParameterizedStatement,
    ) -> Result<u64, DbError> {
        let conn = self.conn.as_mut().ok_or_else(lost_connection)?;
        let password = self.credentials.password();
        let params: Vec<MysqlValue> = statement.params.iter().map(cell_to_mysql).collect();
        conn.exec_drop(&statement.sql, Params::Positional(params))
            .await
            .map_err(|error| map_error(error, true, password))?;
        // Without CLIENT_FOUND_ROWS the server counts changed rows, so an
        // UPDATE that rewrites a value with itself reports zero. The OK
        // packet's info string carries the matched count for UPDATE.
        Ok(matched_rows(&conn.info()).unwrap_or_else(|| conn.affected_rows()))
    }

    async fn ping(&mut self) -> Result<(), DbError> {
        let password = self.credentials.password();
        self.conn
            .as_mut()
            .ok_or_else(lost_connection)?
            .ping()
            .await
            .map_err(|error| map_error(error, true, password))
    }
}

impl MysqlConnection {
    fn new_cancel_handle(&self) -> Arc<MysqlCancelHandle> {
        Arc::new(MysqlCancelHandle {
            opts: self.opts.clone(),
            id: self.conn.as_ref().map_or(0, Conn::id),
            state: Mutex::new(CancelState::Pending),
            finished: AtomicBool::new(false),
            killed: AtomicBool::new(false),
        })
    }
}

/// Reads `Rows matched: N` from an UPDATE's OK-packet info string.
fn matched_rows(info: &str) -> Option<u64> {
    let rest = info.strip_prefix("Rows matched:")?;
    rest.split_whitespace().next()?.parse().ok()
}

fn cell_to_mysql(value: &CellValue) -> MysqlValue {
    match value {
        CellValue::Null => MysqlValue::NULL,
        CellValue::Bool(b) => MysqlValue::Int(i64::from(*b)),
        CellValue::Int(i) => MysqlValue::Int(*i),
        CellValue::Float(f) => MysqlValue::Double(*f),
        CellValue::Decimal(s) | CellValue::Text(s) | CellValue::Json(s) => {
            MysqlValue::Bytes(s.as_bytes().to_vec())
        }
        CellValue::Bytes(b) => MysqlValue::Bytes(b.clone()),
        CellValue::Uuid(u) => MysqlValue::Bytes(u.hyphenated().to_string().into_bytes()),
        CellValue::Date(d) => MysqlValue::Bytes(d.to_string().into_bytes()),
        CellValue::Time(t) => MysqlValue::Bytes(t.to_string().into_bytes()),
        CellValue::Timestamp(ts) => MysqlValue::Bytes(ts.to_string().into_bytes()),
        CellValue::TimestampTz(ts) => MysqlValue::Bytes(ts.to_string().into_bytes()),
        CellValue::Array(_) => MysqlValue::Bytes(format!("{value:?}").into_bytes()),
        CellValue::Other(o) => MysqlValue::Bytes(o.text.as_bytes().to_vec()),
    }
}

async fn run_result<P: Protocol>(
    mut result: QueryResult<'_, '_, P>,
    sink: &mut dyn RowSink,
    cancel: &MysqlCancelHandle,
    password: Option<&str>,
) -> (Result<ExecSummary, DbError>, bool) {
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
                Err(error) => return failure(error, password),
            }
        }
        if let Some(error) = stopped {
            // Release any concurrent public cancellation waiting on PROCESSLIST.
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
        return failure(error, password);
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

fn failure(error: Error, password: Option<&str>) -> (Result<ExecSummary, DbError>, bool) {
    let reusable = !error.is_fatal();
    (Err(map_error(error, true, password)), reusable)
}

fn lost_connection() -> DbError {
    DbError::session_lost("MySQL connection is closed")
}

fn redact(text: String, secret: Option<&str>) -> String {
    match secret {
        Some(secret) if !secret.is_empty() => text.replace(secret, "[REDACTED]"),
        _ => text,
    }
}

fn map_error(error: Error, connected: bool, password: Option<&str>) -> DbError {
    match error {
        Error::Server(error) => {
            let code = match error.code {
                1044 | 1045 | 1698 => ErrorCode::AuthFailed,
                1317 | 1927 => ErrorCode::Cancelled,
                1205 | 3024 => ErrorCode::Timeout,
                _ => ErrorCode::SqlError,
            };
            let detail = redact(error.message, password);
            let message = if detail.is_empty() {
                format!("MySQL server error {}", error.code)
            } else {
                format!("{detail} (server error {})", error.code)
            };
            DbError {
                sqlstate: Some(error.state),
                ..DbError::new(code, message)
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

#[cfg(test)]
mod tests {
    use super::matched_rows;

    #[test]
    fn reads_matched_rows_from_update_info() {
        assert_eq!(
            matched_rows("Rows matched: 1  Changed: 0  Warnings: 0"),
            Some(1)
        );
        assert_eq!(
            matched_rows("Rows matched: 0  Changed: 0  Warnings: 0"),
            Some(0)
        );
        assert_eq!(matched_rows(""), None);
        assert_eq!(matched_rows("Records: 2  Duplicates: 0  Warnings: 0"), None);
    }
}
