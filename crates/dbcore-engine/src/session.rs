//! Sessions: one actor task per open connection.
//!
//! Each session is a Tokio task that owns its `Box<dyn DbConnection>` and
//! takes commands from a channel, which serializes work exactly like a single
//! database connection does. No mutex wraps a connection. Cancellation goes
//! through the connection's [`CancelHandle`], acquired at connect time.

use std::collections::HashMap;
use std::ops::Range;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use dbcore_domain::{
    CancelHandle, Capabilities, ColumnMeta, ConnectConfig, Credentials, DbConnection, DbError,
    DriverKind, ErrorCode, IntrospectQuery, Notice, ParameterizedStatement, ResultRow, RowSink,
    SchemaNode, SinkError, Statement, TableDescription,
};
use dbcore_sql::{Dialect, StatementKind};
use futures::FutureExt as _;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant;

use crate::error::EngineError;
use crate::events::{PROGRESS_INTERVAL, QueryEvent, QueryEventKind, QueryEventSink};
use crate::ids::{QueryId, ResultId, SessionId};
use crate::registry::DriverRegistry;
use crate::result_store::ResultStore;

/// Commands queued per session before `execute` reports the session busy.
const COMMAND_QUEUE: usize = 64;
/// How long `disconnect` waits for the actor to release the connection.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `cancel_query` waits for a driver's side-channel cancel request.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(15);
/// Flush `StoreSink::pending` early when wide rows reach this byte threshold,
/// so backpressure and spill kick in before `chunk_rows` accumulate.
const PENDING_BYTE_LIMIT: usize = 4 * 1024 * 1024;
/// Adaptive clock sampling cap in the hot streaming path: starts at 1 for
/// slow row streams and backs off up to 64 when rows arrive rapidly.
const MAX_PROGRESS_CHECK_STRIDE: u64 = 64;
const FAST_ROW_WINDOW: Duration = Duration::from_millis(5);
const SEARCH_PATH_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Hard cap on stored rows per result; the read stops and the result is
    /// marked truncated.
    pub max_rows: u64,
    /// Rows buffered before they become visible to `fetch_rows`.
    pub chunk_rows: usize,
    pub connect_timeout: Duration,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            max_rows: 1_000_000,
            chunk_rows: crate::result_store::DEFAULT_CHUNK_ROWS,
            connect_timeout: Duration::from_secs(15),
        }
    }
}

/// What to run from the submitted text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecTarget {
    /// Run every statement in the text, in order (an editor selection or a
    /// whole file). Each statement runs exactly as written.
    Script,
    /// Run the statement under the cursor at this byte offset.
    Cursor { byte_offset: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecuteAccepted {
    pub query_id: QueryId,
    /// Byte range from the first statement's start to the last one's end.
    pub statement: Range<usize>,
    /// Byte range of each statement, in run order.
    pub statements: Vec<Range<usize>>,
}

/// A reserved place in the session queue. The caller can acknowledge the
/// query ID before submitting it, so no progress event overtakes the reply.
pub struct PreparedExecution {
    accepted: ExecuteAccepted,
    job: Job,
    permit: mpsc::OwnedPermit<Command>,
    session_control: Arc<SessionControl>,
    shared: Arc<Shared>,
}

impl PreparedExecution {
    #[must_use]
    pub fn accepted(&self) -> &ExecuteAccepted {
        &self.accepted
    }

    pub fn submit(self) -> ExecuteAccepted {
        let closed = lock(&self.session_control.closed);
        if *closed || self.session_control.closing.load(Ordering::SeqCst) {
            drop(closed);
            self.shared.emit(
                &self.job.query_id,
                QueryEventKind::Failed {
                    error: DbError::session_lost("the session was closed"),
                    elapsed: Duration::ZERO,
                    statement: None,
                },
            );
            return self.accepted;
        }
        lock(&self.shared.queries).insert(self.job.query_id.clone(), self.job.control.clone());
        self.permit.send(Command::Execute(self.job));
        drop(closed);
        self.accepted
    }
}

impl std::fmt::Debug for PreparedExecution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedExecution")
            .field("accepted", &self.accepted)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub session_id: SessionId,
    pub driver: DriverKind,
    pub server_version: String,
    pub capabilities: Capabilities,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestConnectionInfo {
    pub server_version: String,
    pub latency_ms: u64,
    pub tls_active: bool,
}

/// Owns every session, the queries in flight, and their results.
pub struct SessionManager {
    registry: DriverRegistry,
    config: EngineConfig,
    shared: Arc<Shared>,
}

struct Shared {
    results: Arc<ResultStore>,
    events: Arc<dyn QueryEventSink>,
    sessions: Mutex<HashMap<SessionId, SessionHandle>>,
    queries: Mutex<HashMap<QueryId, Arc<QueryControl>>>,
    max_rows: u64,
    chunk_rows: usize,
}

#[derive(Clone)]
struct SessionHandle {
    commands: mpsc::Sender<Command>,
    control: Arc<SessionControl>,
    dialect: Dialect,
    metadata: Arc<tokio::sync::Mutex<MetadataConnection>>,
}

struct MetadataConnection {
    config: ConnectConfig,
    credentials: Credentials,
    connection: Option<Box<dyn DbConnection>>,
}

struct SessionControl {
    resource: Mutex<Option<Box<dyn Send>>>,
    driver: DriverKind,
    schema_search_path: Mutex<Arc<[String]>>,
    manual_transaction: AtomicBool,
    /// The query the actor is running. Cancel checks it under this lock so it
    /// never interrupts a different query that started in the meantime.
    running: tokio::sync::Mutex<Option<RunningQuery>>,
    closing: AtomicBool,
    /// Serializes `PreparedExecution::submit` against the actor's final queue
    /// drain so `disconnect` never blocks on an unsubmitted `OwnedPermit` and
    /// no submitted job can miss the drain.
    closed: Mutex<bool>,
    metadata_closing: Notify,
}

struct RunningQuery {
    id: QueryId,
    cancel: Arc<dyn CancelHandle>,
}

struct QueryControl {
    session: SessionId,
    cancelled: AtomicBool,
}

#[derive(Debug, Clone, Copy)]
pub enum TransactionAction {
    Begin,
    Commit,
    Rollback,
}

enum Command {
    Transaction(TransactionAction, oneshot::Sender<Result<(), DbError>>),
    Execute(Job),
    ExecuteDmlBatch(
        Vec<ParameterizedStatement>,
        oneshot::Sender<Result<Vec<u64>, DbError>>,
    ),
    Close(oneshot::Sender<()>),
}

struct Job {
    query_id: QueryId,
    statements: Vec<Statement>,
    dialect: Dialect,
    control: Arc<QueryControl>,
    primary_key_columns: Option<Vec<String>>,
}

impl SessionManager {
    #[must_use]
    pub fn new(
        registry: DriverRegistry,
        results: Arc<ResultStore>,
        events: Arc<dyn QueryEventSink>,
        config: EngineConfig,
    ) -> Self {
        let shared = Arc::new(Shared {
            results,
            events,
            sessions: Mutex::new(HashMap::new()),
            queries: Mutex::new(HashMap::new()),
            max_rows: config.max_rows,
            chunk_rows: config.chunk_rows.max(1),
        });
        Self {
            registry,
            config,
            shared,
        }
    }

    #[must_use]
    pub fn drivers(&self) -> Vec<DriverKind> {
        self.registry.kinds()
    }

    #[must_use]
    pub fn session_count(&self) -> usize {
        lock(&self.shared.sessions).len()
    }

    /// Opens a connection, pings it, and closes it without registering a session.
    pub async fn test_connection(
        &self,
        config: ConnectConfig,
        credentials: Credentials,
    ) -> Result<TestConnectionInfo, EngineError> {
        let kind = config.driver();
        let driver = self
            .registry
            .get(kind)
            .ok_or(EngineError::DriverUnavailable(kind.as_str()))?;
        let started = Instant::now();
        let (server_version, tls_active) =
            tokio::time::timeout(self.config.connect_timeout, async {
                let mut conn = driver.connect(&config, credentials).await?;
                conn.ping().await?;
                Ok::<_, DbError>((conn.server_version(), conn.is_tls_active()))
            })
            .await
            .map_err(|_| {
                DbError::new(
                    ErrorCode::Timeout,
                    format!(
                        "testing the connection timed out after {} s",
                        self.config.connect_timeout.as_secs()
                    ),
                )
            })??;
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(TestConnectionInfo {
            server_version,
            latency_ms,
            tls_active,
        })
    }

    /// Opens a connection and starts its session actor.
    pub async fn connect(
        &self,
        config: ConnectConfig,
        credentials: Credentials,
    ) -> Result<SessionInfo, EngineError> {
        self.connect_with_resource(config, credentials, None).await
    }

    /// Holds a transport resource until the session and its cancellation and
    /// metadata channels have finished with it.
    pub async fn connect_with_resource(
        &self,
        config: ConnectConfig,
        credentials: Credentials,
        resource: Option<Box<dyn Send>>,
    ) -> Result<SessionInfo, EngineError> {
        let kind = config.driver();
        let driver = self
            .registry
            .get(kind)
            .ok_or(EngineError::DriverUnavailable(kind.as_str()))?;
        let (conn, schema_search_path) = tokio::time::timeout(self.config.connect_timeout, async {
            let mut conn = driver.connect(&config, credentials.clone()).await?;
            let schemas = if kind == DriverKind::Postgres {
                read_schema_search_path(conn.as_mut()).await
            } else {
                Arc::default()
            };
            Ok::<_, DbError>((conn, schemas))
        })
        .await
        .map_err(|_| {
            DbError::new(
                ErrorCode::Timeout,
                format!(
                    "connecting timed out after {} s",
                    self.config.connect_timeout.as_secs()
                ),
            )
        })??;

        let session_id = SessionId::generate();
        let info = SessionInfo {
            session_id: session_id.clone(),
            driver: kind,
            server_version: conn.server_version(),
            capabilities: driver.capabilities(),
        };
        let control = Arc::new(SessionControl {
            resource: Mutex::new(resource),
            driver: kind,
            schema_search_path: Mutex::new(schema_search_path),
            manual_transaction: AtomicBool::new(false),
            running: tokio::sync::Mutex::new(None),
            closing: AtomicBool::new(false),
            closed: Mutex::new(false),
            metadata_closing: Notify::new(),
        });
        let (commands, rx) = mpsc::channel(COMMAND_QUEUE);
        lock(&self.shared.sessions).insert(
            session_id.clone(),
            SessionHandle {
                commands,
                control: control.clone(),
                dialect: dialect_of(kind),
                metadata: Arc::new(tokio::sync::Mutex::new(MetadataConnection {
                    config,
                    credentials,
                    connection: None,
                })),
            },
        );
        tokio::spawn(run_session(
            session_id.clone(),
            conn,
            rx,
            control,
            self.shared.clone(),
        ));
        tracing::info!(session_id = %session_id, driver = kind.as_str(), "session opened");
        Ok(info)
    }

    /// Loads one schema level on a connection reserved for metadata.
    pub async fn introspect(
        &self,
        session_id: &SessionId,
        query: IntrospectQuery,
    ) -> Result<Vec<SchemaNode>, EngineError> {
        let session = lock(&self.shared.sessions)
            .get(session_id)
            .cloned()
            .ok_or_else(|| EngineError::SessionNotFound(session_id.to_string()))?;
        let closing = session.control.metadata_closing.notified();
        tokio::pin!(closing);
        // Register the waiter before checking `closing` so a concurrent
        // `disconnect` or panic cannot miss the wakeup.
        closing.as_mut().enable();
        if session.control.closing.load(Ordering::SeqCst) {
            return Err(EngineError::SessionNotFound(session_id.to_string()));
        }
        let introspection = async {
            let mut metadata = session.metadata.lock().await;
            if session.control.closing.load(Ordering::SeqCst) {
                return Err(EngineError::SessionNotFound(session_id.to_string()));
            }
            // Take ownership during I/O so cancellation drops the connection
            // instead of returning a connection with an unread response.
            let mut connection = match metadata.connection.take() {
                Some(connection) => connection,
                None => {
                    let kind = metadata.config.driver();
                    let driver = self
                        .registry
                        .get(kind)
                        .ok_or(EngineError::DriverUnavailable(kind.as_str()))?;
                    driver
                        .connect(&metadata.config, metadata.credentials.clone())
                        .await?
                }
            };
            let result = connection.introspect(query).await;
            if result.is_ok() {
                metadata.connection = Some(connection);
            }
            result.map_err(EngineError::from)
        };
        tokio::select! {
            biased;
            () = &mut closing => Err(EngineError::SessionNotFound(session_id.to_string())),
            result = tokio::time::timeout(self.config.connect_timeout, introspection) => {
                result.map_err(|_| DbError::new(ErrorCode::Timeout, "schema introspection timed out"))?
            }
        }
    }

    /// Loads detailed table metadata on the session's separate metadata connection.
    pub async fn describe_table(
        &self,
        session_id: &SessionId,
        path: Vec<String>,
    ) -> Result<TableDescription, EngineError> {
        let session = lock(&self.shared.sessions)
            .get(session_id)
            .cloned()
            .ok_or_else(|| EngineError::SessionNotFound(session_id.to_string()))?;
        let closing = session.control.metadata_closing.notified();
        tokio::pin!(closing);
        closing.as_mut().enable();
        if session.control.closing.load(Ordering::SeqCst) {
            return Err(EngineError::SessionNotFound(session_id.to_string()));
        }
        let work = async {
            let mut metadata = session.metadata.lock().await;
            if session.control.closing.load(Ordering::SeqCst) {
                return Err(EngineError::SessionNotFound(session_id.to_string()));
            }
            let mut connection = match metadata.connection.take() {
                Some(connection) => connection,
                None => {
                    let kind = metadata.config.driver();
                    let driver = self
                        .registry
                        .get(kind)
                        .ok_or(EngineError::DriverUnavailable(kind.as_str()))?;
                    driver
                        .connect(&metadata.config, metadata.credentials.clone())
                        .await?
                }
            };
            let result = connection.describe_table(&path).await;
            if result.is_ok() {
                metadata.connection = Some(connection);
            }
            result.map_err(EngineError::from)
        };
        tokio::select! {
            biased;
            () = &mut closing => Err(EngineError::SessionNotFound(session_id.to_string())),
            result = tokio::time::timeout(self.config.connect_timeout, work) => {
                result.map_err(|_| DbError::new(ErrorCode::Timeout, "table description timed out"))?
            }
        }
    }

    /// Runs a batch of parameterized DML statements atomically inside a single
    /// transaction (or savepoint when manual transaction mode is active).
    pub async fn execute_dml_batch(
        &self,
        session_id: &SessionId,
        statements: Vec<ParameterizedStatement>,
    ) -> Result<Vec<u64>, EngineError> {
        let handle = lock(&self.shared.sessions)
            .get(session_id)
            .cloned()
            .ok_or_else(|| EngineError::SessionNotFound(session_id.to_string()))?;
        let (reply, received) = oneshot::channel();
        handle
            .commands
            .try_send(Command::ExecuteDmlBatch(statements, reply))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => {
                    EngineError::InvalidRequest("the session queue is full".into())
                }
                mpsc::error::TrySendError::Closed(_) => {
                    EngineError::SessionNotFound(session_id.to_string())
                }
            })?;
        received
            .await
            .map_err(|_| EngineError::SessionNotFound(session_id.to_string()))?
            .map_err(EngineError::from)
    }

    /// Prepares a single browse query, annotating returned columns with PK flags.
    pub fn prepare_browse_query(
        &self,
        session_id: &SessionId,
        sql: &str,
        primary_key_columns: Option<Vec<String>>,
    ) -> Result<PreparedExecution, EngineError> {
        let mut prepared =
            self.prepare_confirmed_query(session_id, sql, ExecTarget::Script, false)?;
        prepared.job.primary_key_columns = primary_key_columns;
        Ok(prepared)
    }

    /// Returns the last schema order observed on the query connection.
    #[must_use]
    pub fn schema_search_path(&self, session_id: &SessionId) -> Arc<[String]> {
        let control = lock(&self.shared.sessions)
            .get(session_id)
            .map(|session| session.control.clone());
        control.map_or_else(Arc::default, |control| {
            lock(&control.schema_search_path).clone()
        })
    }

    #[must_use]
    pub fn has_session(&self, session_id: &SessionId) -> bool {
        lock(&self.shared.sessions).contains_key(session_id)
    }

    /// Returns the SQL dialect for an active session.
    pub fn session_dialect(&self, session_id: &SessionId) -> Result<Dialect, EngineError> {
        lock(&self.shared.sessions)
            .get(session_id)
            .map(|handle| handle.dialect)
            .ok_or_else(|| EngineError::SessionNotFound(session_id.to_string()))
    }

    /// Cancels the running query, skips queued ones, and closes the session.
    /// Closing an unknown session succeeds, so retries are safe.
    pub async fn disconnect(&self, session_id: &SessionId) -> Result<(), EngineError> {
        let Some(handle) = lock(&self.shared.sessions).remove(session_id) else {
            return Ok(());
        };
        handle.control.closing.store(true, Ordering::SeqCst);
        handle.control.metadata_closing.notify_waiters();
        let outcome = tokio::time::timeout(CLOSE_TIMEOUT, async {
            // Never hold `running` across network cancel I/O; otherwise the
            // session actor cannot clear `running` when the query completes.
            let cancel = {
                let running = handle.control.running.lock().await;
                running.as_ref().map(|query| query.cancel.clone())
            };
            let cancellation = match cancel {
                Some(cancel) => cancel.cancel().await,
                None => Ok(()),
            };
            let (done, closed) = oneshot::channel();
            if handle.commands.send(Command::Close(done)).await.is_ok() {
                let _ = closed.await;
            }
            cancellation
        })
        .await;
        lock(&handle.control.resource).take();
        if outcome.is_err() {
            // Ensure spill files for this session are freed even if the driver
            // hung during close.
            let store = self.shared.results.clone();
            let id = session_id.clone();
            let _ = tokio::task::spawn_blocking(move || store.dispose_session(&id)).await;
            return Err(DbError::new(ErrorCode::Timeout, "closing the session timed out").into());
        }
        outcome.unwrap_or(Ok(()))?;
        Ok(())
    }

    /// Closes every session, for shutdown.
    pub async fn disconnect_all(&self) {
        let ids: Vec<_> = lock(&self.shared.sessions).keys().cloned().collect();
        for id in ids {
            if self.disconnect(&id).await.is_err() {
                tracing::warn!(session_id = %id, "disconnect failed during shutdown");
            }
        }
    }

    /// Queues a statement and returns its query ID at once. Progress and the
    /// outcome arrive as [`QueryEvent`]s.
    pub fn execute_query(
        &self,
        session_id: &SessionId,
        sql: &str,
        target: ExecTarget,
    ) -> Result<ExecuteAccepted, EngineError> {
        Ok(self.prepare_query(session_id, sql, target)?.submit())
    }

    /// Validates the statement and reserves room in the session queue.
    pub fn prepare_query(
        &self,
        session_id: &SessionId,
        sql: &str,
        target: ExecTarget,
    ) -> Result<PreparedExecution, EngineError> {
        self.prepare_confirmed_query(session_id, sql, target, false)
    }

    pub fn prepare_confirmed_query(
        &self,
        session_id: &SessionId,
        sql: &str,
        target: ExecTarget,
        needs_confirmation: bool,
    ) -> Result<PreparedExecution, EngineError> {
        let handle = lock(&self.shared.sessions)
            .get(session_id)
            .cloned()
            .ok_or_else(|| EngineError::SessionNotFound(session_id.to_string()))?;
        let ranges = resolve_statements(sql, target, handle.dialect)?;
        if needs_confirmation
            && (ranges.iter().map(Range::len).sum::<usize>() > MAX_CLASSIFY_BYTES
                || ranges
                    .iter()
                    .any(|r| dbcore_sql::is_destructive(&sql[r.clone()], handle.dialect)))
        {
            return Err(DbError::new(
                ErrorCode::ConfirmationRequired,
                "the selected SQL contains a potentially destructive statement",
            )
            .into());
        }
        let statements = ranges
            .iter()
            .map(|r| Statement::new(&sql[r.clone()]))
            .collect();

        let permit = handle
            .commands
            .try_reserve_owned()
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => EngineError::InvalidRequest(
                    "the session has too many queued queries; wait or cancel one".into(),
                ),
                mpsc::error::TrySendError::Closed(_) => {
                    lock(&self.shared.sessions).remove(session_id);
                    EngineError::SessionNotFound(session_id.to_string())
                }
            })?;
        let query_id = QueryId::generate();
        let control = Arc::new(QueryControl {
            session: session_id.clone(),
            cancelled: AtomicBool::new(false),
        });
        let job = Job {
            query_id: query_id.clone(),
            statements,
            dialect: handle.dialect,
            control,
            primary_key_columns: None,
        };
        let covering = ranges.first().map_or(0, |r| r.start)..ranges.last().map_or(0, |r| r.end);
        Ok(PreparedExecution {
            accepted: ExecuteAccepted {
                query_id,
                statement: covering,
                statements: ranges,
            },
            job,
            permit,
            session_control: handle.control,
            shared: self.shared.clone(),
        })
    }

    pub fn queue_transaction(
        &self,
        session_id: &SessionId,
        action: TransactionAction,
    ) -> Result<impl Future<Output = Result<(), EngineError>> + use<>, EngineError> {
        let handle = lock(&self.shared.sessions)
            .get(session_id)
            .cloned()
            .ok_or_else(|| EngineError::SessionNotFound(session_id.to_string()))?;
        let (reply, received) = oneshot::channel();
        handle
            .commands
            .try_send(Command::Transaction(action, reply))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => {
                    EngineError::InvalidRequest("the session queue is full".into())
                }
                mpsc::error::TrySendError::Closed(_) => {
                    EngineError::SessionNotFound(session_id.to_string())
                }
            })?;
        let session_id = session_id.clone();
        Ok(async move {
            received
                .await
                .map_err(|_| EngineError::SessionNotFound(session_id.to_string()))??;
            Ok(())
        })
    }

    /// Cancels a query. Safe to repeat, and a no-op for finished or unknown
    /// queries.
    pub async fn cancel_query(&self, query_id: &QueryId) -> Result<(), EngineError> {
        let Some(query) = lock(&self.shared.queries).get(query_id).cloned() else {
            return Ok(());
        };
        query.cancelled.store(true, Ordering::SeqCst);
        let Some(handle) = lock(&self.shared.sessions).get(&query.session).cloned() else {
            return Ok(());
        };
        let cancel = {
            let running = handle.control.running.lock().await;
            running
                .as_ref()
                .filter(|running| &running.id == query_id)
                .map(|running| running.cancel.clone())
        };
        if let Some(cancel) = cancel {
            tokio::time::timeout(CANCEL_TIMEOUT, cancel.cancel())
                .await
                .map_err(|_| {
                    DbError::new(ErrorCode::Timeout, "cancelling the query timed out")
                })??;
        }
        Ok(())
    }
}

impl std::fmt::Debug for SessionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionManager")
            .field("registry", &self.registry)
            .field("config", &self.config)
            .field("sessions", &self.session_count())
            .finish_non_exhaustive()
    }
}

/// The lexical rules for a driver's SQL.
#[must_use]
pub const fn dialect_of(kind: DriverKind) -> Dialect {
    match kind {
        DriverKind::Sqlite => Dialect::Sqlite,
        DriverKind::Postgres => Dialect::Postgres,
        DriverKind::Mysql => Dialect::Mysql,
    }
}

/// Picks the statements to run from the submitted text.
fn resolve_statements(
    sql: &str,
    target: ExecTarget,
    dialect: Dialect,
) -> Result<Vec<Range<usize>>, EngineError> {
    match target {
        ExecTarget::Script => {
            let ranges: Vec<_> = dbcore_sql::split_statements(sql, dialect)
                .into_iter()
                .map(|span| span.range)
                .collect();
            if ranges.is_empty() {
                return Err(EngineError::InvalidRequest(
                    "the text contains no statement".into(),
                ));
            }
            Ok(ranges)
        }
        ExecTarget::Cursor { byte_offset } => {
            if !sql.is_char_boundary(byte_offset) {
                return Err(EngineError::InvalidRequest(
                    "the cursor offset is outside the text".into(),
                ));
            }
            dbcore_sql::statement_at(sql, byte_offset, dialect)
                .map(|span| vec![span.range])
                .ok_or_else(|| EngineError::InvalidRequest("there is no statement to run".into()))
        }
    }
}

async fn run_session(
    session_id: SessionId,
    mut conn: Box<dyn DbConnection>,
    mut commands: mpsc::Receiver<Command>,
    control: Arc<SessionControl>,
    shared: Arc<Shared>,
) {
    let mut panicked = None;
    let closed = loop {
        let Some(command) = commands.recv().await else {
            break None;
        };
        match command {
            Command::Execute(job) => {
                let query_id = job.query_id.clone();
                let started = Instant::now();
                let outcome =
                    AssertUnwindSafe(run_job(conn.as_mut(), &job, &session_id, &control, &shared))
                        .catch_unwind()
                        .await;
                lock(&shared.queries).remove(&query_id);
                if outcome.is_err() {
                    // The panic already went to stderr through the panic hook.
                    *control.running.lock().await = None;
                    tracing::error!(session_id = %session_id, query_id = %query_id, "session task panicked; closing the session");
                    panicked = Some((query_id, started.elapsed()));
                    break None;
                }
            }
            Command::Transaction(action, reply) => {
                let result = AssertUnwindSafe(run_transaction(conn.as_mut(), action, &control))
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| {
                        Err(DbError::session_lost(
                            "transaction control failed; reconnect to continue",
                        ))
                    });
                let lost = result
                    .as_ref()
                    .is_err_and(|error| error.code == ErrorCode::SessionLost);
                let _ = reply.send(result);
                if lost {
                    break None;
                }
            }
            Command::ExecuteDmlBatch(statements, reply) => {
                let result = AssertUnwindSafe(run_dml_batch(conn.as_mut(), &statements, &control))
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| {
                        Err(DbError::session_lost(
                            "applying table edits failed unexpectedly; reconnect to continue",
                        ))
                    });
                let lost = result
                    .as_ref()
                    .is_err_and(|error| error.code == ErrorCode::SessionLost);
                let _ = reply.send(result);
                if lost {
                    break None;
                }
            }
            Command::Close(done) => break Some(done),
        }
    };

    // Wake any in-flight introspection and mark the session closed even if
    // exit was caused by a panic rather than an explicit `disconnect`.
    control.closing.store(true, Ordering::SeqCst);
    control.metadata_closing.notify_waiters();
    lock(&shared.sessions).remove(&session_id);
    // Flip `closed` under the gate before closing & draining so no
    // `PreparedExecution` can send into the channel after we stop draining,
    // and we never block waiting on an unsubmitted `OwnedPermit`.
    {
        let mut closed_flag = lock(&control.closed);
        *closed_flag = true;
        commands.close();
    }
    let mut drained_jobs = Vec::new();
    let mut extra_close = Vec::new();
    while let Ok(command) = commands.try_recv() {
        match command {
            Command::Execute(job) => {
                lock(&shared.queries).remove(&job.query_id);
                drained_jobs.push(job.query_id);
            }
            Command::Transaction(_, _) | Command::ExecuteDmlBatch(_, _) => {}
            Command::Close(done) => extra_close.push(done),
        }
    }
    // Dispose session results and drop the connection before emitting terminal
    // failure events so callers reacting to them never see stale handles.
    let store = shared.results.clone();
    let dispose_id = session_id.clone();
    let _ = tokio::task::spawn_blocking(move || store.dispose_session(&dispose_id)).await;
    drop(conn);
    lock(&control.resource).take();
    if let Some((query_id, elapsed)) = panicked {
        shared.emit(
            &query_id,
            QueryEventKind::Failed {
                error: DbError::internal(
                    "the session failed unexpectedly and was closed; reconnect to continue",
                ),
                elapsed,
                statement: None,
            },
        );
    }
    for query_id in drained_jobs {
        shared.emit(
            &query_id,
            QueryEventKind::Failed {
                error: DbError::session_lost("the session was closed"),
                elapsed: Duration::ZERO,
                statement: None,
            },
        );
    }
    tracing::info!(session_id = %session_id, "session closed");
    if let Some(done) = closed {
        let _ = done.send(());
    }
    for done in extra_close {
        let _ = done.send(());
    }
}

async fn run_dml_batch(
    conn: &mut dyn DbConnection,
    statements: &[ParameterizedStatement],
    control: &SessionControl,
) -> Result<Vec<u64>, DbError> {
    if control.closing.load(Ordering::SeqCst) {
        return Err(DbError::session_lost("the session was closed"));
    }
    let manual = control.manual_transaction.load(Ordering::SeqCst);
    let begin_sql = if manual {
        "SAVEPOINT quarry_edit_batch"
    } else if control.driver == DriverKind::Mysql {
        "START TRANSACTION"
    } else {
        "BEGIN"
    };
    conn.execute_query(&Statement::new(begin_sql), &mut DiscardRows)
        .await?;

    let mut counts = Vec::with_capacity(statements.len());
    for (index, stmt) in statements.iter().enumerate() {
        let outcome =
            conn.execute_parameterized(stmt)
                .await
                .and_then(|matched| match stmt.expected_rows {
                    Some(expected) if matched != expected => Err(DbError::new(
                        ErrorCode::SqlError,
                        format!(
                            "edit {} matched {matched} rows instead of {expected}; the row changed \
                         or was deleted since it was loaded. No edits were applied. Refresh \
                         and try again",
                            index + 1
                        ),
                    )),
                    _ => Ok(matched),
                });
        match outcome {
            Ok(affected) => counts.push(affected),
            Err(error) => {
                if manual {
                    let _ = conn
                        .execute_query(
                            &Statement::new("ROLLBACK TO SAVEPOINT quarry_edit_batch"),
                            &mut DiscardRows,
                        )
                        .await;
                    let _ = conn
                        .execute_query(
                            &Statement::new("RELEASE SAVEPOINT quarry_edit_batch"),
                            &mut DiscardRows,
                        )
                        .await;
                } else {
                    let _ = conn
                        .execute_query(&Statement::new("ROLLBACK"), &mut DiscardRows)
                        .await;
                }
                return Err(error);
            }
        }
    }

    let commit_sql = if manual {
        "RELEASE SAVEPOINT quarry_edit_batch"
    } else {
        "COMMIT"
    };
    if let Err(error) = conn
        .execute_query(&Statement::new(commit_sql), &mut DiscardRows)
        .await
    {
        if !manual {
            let _ = conn
                .execute_query(&Statement::new("ROLLBACK"), &mut DiscardRows)
                .await;
        }
        return Err(error);
    }
    Ok(counts)
}

async fn run_transaction(
    conn: &mut dyn DbConnection,
    action: TransactionAction,
    control: &SessionControl,
) -> Result<(), DbError> {
    if control.closing.load(Ordering::SeqCst) {
        return Err(DbError::session_lost("the session was closed"));
    }
    let open = control.manual_transaction.load(Ordering::SeqCst);
    let sql = match (action, open, control.driver) {
        (TransactionAction::Begin, false, DriverKind::Mysql) => {
            // START TRANSACTION implicitly commits an existing MySQL transaction.
            if conn.is_transaction_open().await? == Some(true) {
                return Err(DbError::sql("a database transaction is already open", None));
            }
            "START TRANSACTION"
        }
        (TransactionAction::Begin, false, _) => "BEGIN",
        (TransactionAction::Commit, true, _) => "COMMIT",
        (TransactionAction::Rollback, true, _) => "ROLLBACK",
        (TransactionAction::Begin, true, _) => {
            return Err(DbError::sql("a manual transaction is already open", None));
        }
        _ => return Err(DbError::sql("no manual transaction is open", None)),
    };
    if matches!(action, TransactionAction::Commit) {
        ensure_transaction_open(conn).await?;
        if control.driver == DriverKind::Postgres {
            // Postgres otherwise accepts COMMIT on an aborted transaction and rolls it back.
            conn.execute_query(&Statement::new("SELECT 1"), &mut DiscardRows)
                .await?;
        }
    }
    let already_rolled_back = matches!(action, TransactionAction::Rollback)
        && control.driver == DriverKind::Sqlite
        && conn.is_transaction_open().await? == Some(false);
    if !already_rolled_back {
        conn.execute_query(&Statement::new(sql), &mut DiscardRows)
            .await?;
    }
    if open && control.driver == DriverKind::Mysql {
        conn.execute_query(&Statement::new("SET autocommit = 1"), &mut DiscardRows)
            .await
            .map_err(|_| {
                DbError::session_lost(
                    "transaction ended, but restoring autocommit failed; reconnect to continue",
                )
            })?;
    }
    control.manual_transaction.store(!open, Ordering::SeqCst);
    if open && control.driver == DriverKind::Postgres {
        refresh_schema_search_path(conn, control).await;
    }
    Ok(())
}

async fn refresh_schema_search_path(conn: &mut dyn DbConnection, control: &SessionControl) {
    let schemas = read_schema_search_path(conn).await;
    *lock(&control.schema_search_path) = schemas;
}

async fn read_schema_search_path(conn: &mut dyn DbConnection) -> Arc<[String]> {
    match tokio::time::timeout(SEARCH_PATH_TIMEOUT, conn.schema_search_path()).await {
        Ok(Ok(schemas)) => schemas.into(),
        Ok(Err(error)) => {
            tracing::debug!(code = %error.code, "could not read the session schema order");
            Arc::default()
        }
        Err(_) => {
            tracing::debug!("reading the session schema order timed out");
            Arc::default()
        }
    }
}

fn may_change_schema_search_path(kind: StatementKind, sql: &str) -> bool {
    const SET_CONFIG: &[u8] = b"set_config";
    matches!(
        kind,
        StatementKind::Tx | StatementKind::Ddl | StatementKind::Unknown
    ) || sql
        .as_bytes()
        .windows(SET_CONFIG.len())
        .any(|word| word.eq_ignore_ascii_case(SET_CONFIG))
}

async fn ensure_transaction_open(conn: &mut dyn DbConnection) -> Result<(), DbError> {
    if conn.is_transaction_open().await? == Some(false) {
        return Err(DbError::sql(
            "the database ended this transaction; use Rollback to leave manual mode",
            None,
        ));
    }
    Ok(())
}

struct DiscardRows;

#[async_trait]
impl RowSink for DiscardRows {
    async fn columns(&mut self, _: Vec<ColumnMeta>) -> Result<(), SinkError> {
        Ok(())
    }
    async fn row(&mut self, _: ResultRow) -> Result<(), SinkError> {
        Ok(())
    }
}

/// Statements longer than this are not classified: parsing them would
/// delay the script for a label nobody needs.
const MAX_CLASSIFY_BYTES: usize = 64 * 1024;

/// How one statement of a script ended.
struct StatementOutcome {
    result_id: Option<ResultId>,
    rows: u64,
    rows_affected: Option<u64>,
    truncated: bool,
    error: Option<DbError>,
}

async fn run_job(
    conn: &mut dyn DbConnection,
    job: &Job,
    session_id: &SessionId,
    control: &SessionControl,
    shared: &Shared,
) {
    let started = Instant::now();
    let mut last_result = None;
    let mut last_rows = 0;
    let mut affected: Option<u64> = None;
    let mut truncated = false;

    let manual = control.manual_transaction.load(Ordering::SeqCst);
    for (index, statement) in job.statements.iter().enumerate() {
        let kind = if statement.sql.len() <= MAX_CLASSIFY_BYTES || manual {
            dbcore_sql::classify(&statement.sql, job.dialect)
        } else {
            StatementKind::Unknown
        };
        if manual {
            let state = ensure_transaction_open(conn).await;
            let invalid_statement = kind == StatementKind::Tx
                || kind == StatementKind::Unknown
                || (kind == StatementKind::Ddl && control.driver == DriverKind::Mysql);
            let allowed = state.and_then(|()| {
                if invalid_statement {
                    return Err(DbError::sql(
                        "this statement cannot run in a manual transaction; use the transaction controls first",
                        None,
                    ));
                }
                Ok(())
            });
            if let Err(error) = allowed {
                shared.emit(
                    &job.query_id,
                    QueryEventKind::Failed {
                        error,
                        elapsed: started.elapsed(),
                        statement: Some(index),
                    },
                );
                return;
            }
        }
        let cancel = match admit(conn, job, control).await {
            Ok(cancel) => cancel,
            Err(error) => {
                shared.emit(
                    &job.query_id,
                    QueryEventKind::Failed {
                        elapsed: if index == 0 {
                            Duration::ZERO
                        } else {
                            started.elapsed()
                        },
                        error,
                        statement: None,
                    },
                );
                return;
            }
        };
        if index == 0 {
            shared.emit(&job.query_id, QueryEventKind::Started);
        }
        shared.emit(
            &job.query_id,
            QueryEventKind::StatementStarted {
                statement: index,
                kind,
            },
        );

        let statement_started = Instant::now();
        let outcome = run_statement(
            conn, job, index, statement, session_id, control, shared, cancel,
        )
        .await;
        if control.driver == DriverKind::Postgres
            && outcome.error.is_none()
            && may_change_schema_search_path(kind, &statement.sql)
        {
            refresh_schema_search_path(conn, control).await;
        }
        shared.emit(
            &job.query_id,
            QueryEventKind::StatementDone {
                statement: index,
                result_id: outcome.result_id.clone(),
                rows: outcome.rows,
                rows_affected: outcome.rows_affected,
                elapsed: statement_started.elapsed(),
                truncated: outcome.truncated,
                error: outcome.error.clone(),
            },
        );
        if let Some(error) = outcome.error {
            shared.emit(
                &job.query_id,
                QueryEventKind::Failed {
                    error,
                    elapsed: started.elapsed(),
                    statement: Some(index),
                },
            );
            return;
        }
        if outcome.result_id.is_some() {
            last_result = outcome.result_id;
            last_rows = outcome.rows;
        }
        if let Some(n) = outcome.rows_affected {
            affected = Some(affected.unwrap_or(0).saturating_add(n));
        }
        truncated |= outcome.truncated;
    }

    shared.emit(
        &job.query_id,
        QueryEventKind::Finished {
            result_id: last_result,
            rows: last_rows,
            rows_affected: affected,
            elapsed: started.elapsed(),
            truncated,
        },
    );
}

/// Marks the next statement as running and returns its cancel handle, or
/// the reason it must not start.
async fn admit(
    conn: &mut dyn DbConnection,
    job: &Job,
    control: &SessionControl,
) -> Result<Arc<dyn CancelHandle>, DbError> {
    let mut running = control.running.lock().await;
    if control.closing.load(Ordering::SeqCst) {
        return Err(DbError::session_lost("the session was closed"));
    }
    if job.control.cancelled.load(Ordering::SeqCst) {
        return Err(DbError::cancelled());
    }
    let cancel = conn.cancel_handle();
    *running = Some(RunningQuery {
        id: job.query_id.clone(),
        cancel: cancel.clone(),
    });
    Ok(cancel)
}

#[allow(clippy::too_many_arguments)] // Borrowed actor state; bundling it adds nothing.
async fn run_statement(
    conn: &mut dyn DbConnection,
    job: &Job,
    index: usize,
    statement: &Statement,
    session_id: &SessionId,
    control: &SessionControl,
    shared: &Shared,
    cancel: Arc<dyn CancelHandle>,
) -> StatementOutcome {
    let started = Instant::now();
    let mut sink = StoreSink::new(
        job,
        index,
        session_id,
        &control.closing,
        shared,
        started,
        cancel,
    );
    let outcome = conn.execute_query(statement, &mut sink).await;
    *control.running.lock().await = None;
    // A failed final flush is recorded in the sink and reported below.
    let _ = sink.flush().await;

    let rows = sink.rows;
    let result_id = sink.result_id.take();
    if let Some(err) = sink.store_error.take() {
        dispose_blocking(&shared.results, result_id.as_ref()).await;
        return StatementOutcome {
            result_id: None,
            rows,
            rows_affected: None,
            truncated: false,
            error: Some(DbError::internal(err.to_string())),
        };
    }
    match (outcome, sink.stop) {
        (_, Some(SinkError::CapReached)) => {
            finish_blocking(&shared.results, result_id.as_ref(), true).await;
            StatementOutcome {
                result_id,
                rows,
                rows_affected: None,
                truncated: true,
                error: None,
            }
        }
        (Ok(summary), _) => {
            finish_blocking(&shared.results, result_id.as_ref(), false).await;
            StatementOutcome {
                result_id,
                rows,
                rows_affected: summary.rows_affected,
                truncated: false,
                error: None,
            }
        }
        (Err(error), stop) => {
            dispose_blocking(&shared.results, result_id.as_ref()).await;
            let cancelled =
                stop == Some(SinkError::Cancelled) || job.control.cancelled.load(Ordering::SeqCst);
            let error = if cancelled {
                DbError::cancelled()
            } else if error.code == ErrorCode::Cancelled {
                error
            } else if control.closing.load(Ordering::SeqCst) {
                DbError::session_lost("the session was closed")
            } else {
                error
            };
            StatementOutcome {
                result_id: None,
                rows,
                rows_affected: None,
                truncated: false,
                error: Some(error),
            }
        }
    }
}

async fn dispose_blocking(results: &Arc<ResultStore>, id: Option<&ResultId>) {
    let Some(id) = id.cloned() else { return };
    let store = results.clone();
    let _ = tokio::task::spawn_blocking(move || store.dispose(&id)).await;
}

async fn finish_blocking(results: &Arc<ResultStore>, id: Option<&ResultId>, truncated: bool) {
    let Some(id) = id.cloned() else { return };
    let store = results.clone();
    let _ = tokio::task::spawn_blocking(move || store.finish(&id, truncated)).await;
}

impl Shared {
    fn emit(&self, query_id: &QueryId, kind: QueryEventKind) {
        self.events.emit(QueryEvent {
            query_id: query_id.clone(),
            kind,
        });
    }
}

/// Feeds driver rows into the [`ResultStore`], enforcing the row cap and
/// cancellation, and throttling progress events.
struct StoreSink<'a> {
    job: &'a Job,
    /// Index of the statement within the script.
    statement: usize,
    /// Stops server-side work when the row cap ends the read early.
    cancel: Arc<dyn CancelHandle>,
    session_id: &'a SessionId,
    closing: &'a AtomicBool,
    shared: &'a Shared,
    result_id: Option<ResultId>,
    pending: Vec<ResultRow>,
    pending_bytes: usize,
    rows: u64,
    started: Instant,
    last_progress: Instant,
    last_clock_check: Instant,
    rows_since_clock_check: u64,
    clock_check_stride: u64,
    stop: Option<SinkError>,
    /// Storing rows failed; the query fails with this error.
    store_error: Option<EngineError>,
}

impl<'a> StoreSink<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        job: &'a Job,
        statement: usize,
        session_id: &'a SessionId,
        closing: &'a AtomicBool,
        shared: &'a Shared,
        started: Instant,
        cancel: Arc<dyn CancelHandle>,
    ) -> Self {
        Self {
            job,
            statement,
            cancel,
            session_id,
            closing,
            shared,
            result_id: None,
            pending: Vec::new(),
            pending_bytes: 0,
            rows: 0,
            started,
            last_progress: started,
            last_clock_check: started,
            rows_since_clock_check: 0,
            clock_check_stride: 1,
            stop: None,
            store_error: None,
        }
    }

    fn halt(&mut self, reason: SinkError) -> Result<(), SinkError> {
        self.stop = Some(reason);
        Err(reason)
    }

    /// Makes buffered rows visible to `fetch_rows`. Storing may write to the
    /// spill file, so it runs on the blocking pool; awaiting it is what
    /// slows the driver down when the disk is slow.
    async fn flush(&mut self) -> Result<(), SinkError> {
        let Some(id) = self.result_id.clone() else {
            return Ok(());
        };
        if self.pending.is_empty() {
            return Ok(());
        }
        let rows = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        let store = self.shared.results.clone();
        let stored = tokio::task::spawn_blocking(move || store.append(&id, rows))
            .await
            .unwrap_or_else(|_| Err(EngineError::Storage("storing rows failed".into())));
        match stored {
            Ok(()) => Ok(()),
            Err(err) => {
                tracing::error!(query_id = %self.job.query_id, error = %err, "storing rows failed");
                self.store_error = Some(err);
                self.halt(SinkError::Closed)
            }
        }
    }
}

#[async_trait]
impl RowSink for StoreSink<'_> {
    async fn columns(&mut self, mut columns: Vec<ColumnMeta>) -> Result<(), SinkError> {
        if self.job.control.cancelled.load(Ordering::SeqCst) {
            return self.halt(SinkError::Cancelled);
        }
        if self.closing.load(Ordering::SeqCst) {
            return self.halt(SinkError::Closed);
        }
        if let Some(pk_columns) = &self.job.primary_key_columns {
            for col in &mut columns {
                col.is_primary_key = Some(pk_columns.iter().any(|pk| pk == &col.name));
            }
        }
        let result_id = ResultId::generate();
        let store = self.shared.results.clone();
        let create_id = result_id.clone();
        let session_id = self.session_id.clone();
        let store_cols = columns.clone();
        let _ =
            tokio::task::spawn_blocking(move || store.create(create_id, session_id, store_cols))
                .await;
        // Evicted results simply answer NOT_FOUND on their next fetch.
        self.shared.emit(
            &self.job.query_id,
            QueryEventKind::Columns {
                statement: self.statement,
                result_id: result_id.clone(),
                columns,
            },
        );
        self.result_id = Some(result_id);
        Ok(())
    }

    fn notice(&mut self, notice: Notice) {
        self.shared.emit(
            &self.job.query_id,
            QueryEventKind::Notice {
                statement: self.statement,
                notice,
            },
        );
    }

    async fn row(&mut self, row: ResultRow) -> Result<(), SinkError> {
        if self.job.control.cancelled.load(Ordering::SeqCst) {
            return self.halt(SinkError::Cancelled);
        }
        if self.closing.load(Ordering::Relaxed) {
            return self.halt(SinkError::Closed);
        }
        if self.rows >= self.shared.max_rows {
            // Dropping a network driver's row stream does not stop the
            // server from producing rows; cancel while the statement still
            // runs. Drivers treat cancellation as idempotent.
            match tokio::time::timeout(CANCEL_TIMEOUT, self.cancel.cancel()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::warn!(query_id = %self.job.query_id, code = %err.code, "cancelling at the row cap failed");
                }
                Err(_) => {
                    tracing::warn!(query_id = %self.job.query_id, "cancelling at the row cap timed out");
                }
            }
            return self.halt(SinkError::CapReached);
        }
        if self.result_id.is_none() {
            // A driver that sends rows without columns breaks the port
            // contract; refuse the rows rather than store them unlabeled.
            return self.halt(SinkError::Closed);
        }
        self.pending_bytes += row
            .iter()
            .map(dbcore_domain::CellValue::approx_size)
            .sum::<usize>();
        self.pending.push(row);
        self.rows += 1;
        let flushed = if self.pending.len() >= self.shared.chunk_rows
            || self.pending_bytes >= PENDING_BYTE_LIMIT
        {
            self.flush().await?;
            true
        } else {
            false
        };
        self.rows_since_clock_check += 1;
        if self.rows == 1 || flushed || self.rows_since_clock_check >= self.clock_check_stride {
            let now = Instant::now();
            self.rows_since_clock_check = 0;
            if now.duration_since(self.last_clock_check) < FAST_ROW_WINDOW {
                self.clock_check_stride =
                    (self.clock_check_stride * 2).min(MAX_PROGRESS_CHECK_STRIDE);
            } else {
                self.clock_check_stride = 1;
            }
            self.last_clock_check = now;
            if self.rows == 1 || now.duration_since(self.last_progress) >= PROGRESS_INTERVAL {
                self.flush().await?;
                self.last_progress = now;
                if let Some(result_id) = self.result_id.clone() {
                    self.shared.emit(
                        &self.job.query_id,
                        QueryEventKind::Progress {
                            statement: self.statement,
                            result_id,
                            rows: self.rows,
                            elapsed: now.duration_since(self.started),
                        },
                    );
                }
            }
        }
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Critical sections are single map operations, so a poisoned lock never
    // guards half-updated state.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_run_every_statement() {
        assert_eq!(
            resolve_statements(" SELECT 1; ", ExecTarget::Script, Dialect::Sqlite).unwrap(),
            vec![Range { start: 1, end: 9 }]
        );
        assert_eq!(
            resolve_statements("SELECT 1; SELECT 2", ExecTarget::Script, Dialect::Sqlite).unwrap(),
            [0..8, 10..18]
        );
        assert!(
            resolve_statements("-- only a comment", ExecTarget::Script, Dialect::Sqlite).is_err()
        );
    }

    #[test]
    fn cursor_selects_the_surrounding_statement() {
        let sql = "SELECT 1;\nSELECT 2";
        assert_eq!(
            resolve_statements(sql, ExecTarget::Cursor { byte_offset: 12 }, Dialect::Sqlite)
                .unwrap(),
            vec![Range { start: 10, end: 18 }]
        );
        assert!(
            resolve_statements(sql, ExecTarget::Cursor { byte_offset: 99 }, Dialect::Sqlite)
                .is_err()
        );
    }
}
