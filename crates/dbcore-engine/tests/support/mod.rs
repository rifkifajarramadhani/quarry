//! An in-memory driver whose behaviour is chosen by the statement text.
//!
//! | SQL              | Behaviour                                          |
//! |------------------|----------------------------------------------------|
//! | `rows N`         | one `n` column with values `0..N`                  |
//! | `slow N MS`      | `N` rows, sleeping `MS` ms before each             |
//! | `endless`        | rows until the sink refuses one                    |
//! | `block`          | waits until cancelled                              |
//! | `dml`            | no rows, three rows affected                       |
//! | `fail`           | a `SQL_ERROR`                                      |
//! | `panic`          | panics inside `execute`                            |
//! | `BEGIN` etc.     | transaction control, recorded in `FakeDriver::log` |
//!
//! Parameterized statements of the form `matched N` report `N` matched rows
//! and are recorded in the log too.

#![allow(dead_code)] // Each test binary uses a different subset.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use dbcore_domain::{
    CancelHandle, Capabilities, CellValue, ColumnMeta, ConnectConfig, Credentials, DatabaseDriver,
    DbConnection, DbError, DriverKind, ExecSummary, IntrospectQuery, ParameterizedStatement,
    RowSink, SchemaNode, SqliteConfig, Statement,
};
use dbcore_engine::{
    DriverRegistry, EngineConfig, QueryEvent, QueryEventKind, QueryEventSink, QueryId, ResultStore,
    SessionManager, StoreConfig,
};
use tokio::sync::mpsc;

#[derive(Debug, Default)]
pub struct FakeDriver {
    /// Cancellations requested through any connection's handle.
    pub cancels: Arc<AtomicUsize>,
    /// Transaction control and parameterized statements, in order.
    pub log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl DatabaseDriver for FakeDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Sqlite
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            cancel: true,
            ..Capabilities::default()
        }
    }

    async fn connect(
        &self,
        _config: &ConnectConfig,
        _credentials: Credentials,
    ) -> Result<Box<dyn DbConnection>, DbError> {
        Ok(Box::new(FakeConnection {
            interrupted: Arc::new(FakeCancel(AtomicBool::new(false), self.cancels.clone())),
            cancels: self.cancels.clone(),
            log: self.log.clone(),
        }))
    }
}

#[derive(Debug)]
struct FakeConnection {
    interrupted: Arc<FakeCancel>,
    cancels: Arc<AtomicUsize>,
    log: Arc<Mutex<Vec<String>>>,
}

/// Behaves like `sqlite3_interrupt`: the flag only affects a statement that
/// is running, because each statement clears it when it starts.
#[derive(Debug)]
struct FakeCancel(AtomicBool, Arc<AtomicUsize>);

#[async_trait]
impl CancelHandle for FakeCancel {
    async fn cancel(&self) -> Result<(), DbError> {
        self.0.store(true, Ordering::SeqCst);
        self.1.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl FakeConnection {
    fn is_interrupted(&self) -> bool {
        self.interrupted.0.swap(false, Ordering::SeqCst)
    }
}

#[async_trait]
impl DbConnection for FakeConnection {
    fn cancel_handle(&mut self) -> Arc<dyn CancelHandle> {
        self.interrupted = Arc::new(FakeCancel(AtomicBool::new(false), self.cancels.clone()));
        self.interrupted.clone()
    }

    fn server_version(&self) -> String {
        "Fake 1.0".into()
    }

    async fn execute_query(
        &mut self,
        statement: &Statement,
        sink: &mut dyn RowSink,
    ) -> Result<ExecSummary, DbError> {
        let words: Vec<&str> = statement.sql.split_whitespace().collect();
        let (count, delay) = match words.as_slice() {
            ["rows", n] => (n.parse().ok(), None),
            ["slow", n, ms] => (n.parse().ok(), ms.parse().ok().map(Duration::from_millis)),
            ["endless"] => (None, None),
            ["block"] => loop {
                if self.is_interrupted() {
                    return Err(DbError::cancelled());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            },
            ["dml"] => {
                return Ok(ExecSummary {
                    rows_returned: 0,
                    rows_affected: Some(3),
                    returns_rows: false,
                });
            }
            ["fail"] => return Err(DbError::sql("near \"fail\": syntax error", None)),
            ["panic"] => panic!("fake driver panic"),
            [
                "BEGIN" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE",
                ..,
            ] => {
                self.log.lock().expect("log").push(statement.sql.clone());
                return Ok(ExecSummary {
                    rows_returned: 0,
                    rows_affected: None,
                    returns_rows: false,
                });
            }
            _ => return Err(DbError::sql("unknown fake statement", None)),
        };

        sink.columns(vec![ColumnMeta::new("n", Some("INTEGER".into()))])
            .await?;
        let mut produced: u64 = 0;
        while count.is_none_or(|n| produced < n) {
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            } else if produced.is_multiple_of(128) {
                tokio::task::yield_now().await;
            }
            if self.is_interrupted() {
                return Err(DbError::cancelled());
            }
            let value = i64::try_from(produced).expect("row index fits in i64");
            sink.row(vec![CellValue::Int(value)]).await?;
            produced += 1;
        }
        Ok(ExecSummary {
            rows_returned: produced,
            rows_affected: None,
            returns_rows: true,
        })
    }

    async fn introspect(&mut self, query: IntrospectQuery) -> Result<Vec<SchemaNode>, DbError> {
        if let IntrospectQuery::Path(path) = query
            && path.first().map(String::as_str) == Some("slow_introspect")
        {
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
        Ok(vec![SchemaNode {
            kind: dbcore_domain::SchemaNodeKind::Table,
            name: "users".into(),
            detail: None,
            has_children: true,
        }])
    }

    async fn execute_parameterized(
        &mut self,
        statement: &ParameterizedStatement,
    ) -> Result<u64, DbError> {
        self.log.lock().expect("log").push(statement.sql.clone());
        match statement
            .sql
            .split_whitespace()
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["matched", n] => Ok(n.parse().expect("matched count")),
            _ => Err(DbError::sql("unknown fake statement", None)),
        }
    }

    async fn ping(&mut self) -> Result<(), DbError> {
        Ok(())
    }
}

/// Collects events in order.
#[derive(Debug)]
pub struct ChannelEvents(pub mpsc::UnboundedSender<QueryEvent>);

impl QueryEventSink for ChannelEvents {
    fn emit(&self, event: QueryEvent) {
        let _ = self.0.send(event);
    }
}

pub struct Harness {
    pub manager: SessionManager,
    pub driver: Arc<FakeDriver>,
    pub results: Arc<ResultStore>,
    pub events: mpsc::UnboundedReceiver<QueryEvent>,
    /// Events read while waiting for a different query.
    pub seen: Vec<QueryEvent>,
}

pub fn harness(config: EngineConfig) -> Harness {
    harness_with_store(
        config.clone(),
        StoreConfig {
            chunk_rows: config.chunk_rows,
            ..StoreConfig::default()
        },
    )
}

/// A harness whose result store uses `store` (for spill and LRU tests).
pub fn harness_with_store(config: EngineConfig, store: StoreConfig) -> Harness {
    let driver = Arc::new(FakeDriver::default());
    let mut registry = DriverRegistry::new();
    registry.register(driver.clone());
    let results = Arc::new(ResultStore::new(store));
    let (tx, events) = mpsc::unbounded_channel();
    let manager = SessionManager::new(
        registry,
        results.clone(),
        Arc::new(ChannelEvents(tx)),
        config,
    );
    Harness {
        manager,
        driver,
        results,
        events,
        seen: Vec::new(),
    }
}

pub fn fake_config() -> ConnectConfig {
    ConnectConfig::Sqlite(SqliteConfig {
        path: "fake.db".into(),
        create_if_missing: false,
        read_only: false,
    })
}

impl Harness {
    /// Waits for an event for `query` that matches `pred`, keeping the rest.
    pub async fn wait_for(
        &mut self,
        query: &QueryId,
        pred: impl Fn(&QueryEventKind) -> bool,
    ) -> QueryEventKind {
        if let Some(pos) = self
            .seen
            .iter()
            .position(|e| &e.query_id == query && pred(&e.kind))
        {
            return self.seen.remove(pos).kind;
        }
        let wait = async {
            loop {
                let event = self.events.recv().await.expect("event channel open");
                if &event.query_id == query && pred(&event.kind) {
                    return event.kind;
                }
                self.seen.push(event);
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("timed out waiting for a query event")
    }

    /// Waits for the final `Finished` or `Failed` event of `query`.
    pub async fn outcome(&mut self, query: &QueryId) -> QueryEventKind {
        self.wait_for(query, |k| {
            matches!(
                k,
                QueryEventKind::Finished { .. } | QueryEventKind::Failed { .. }
            )
        })
        .await
    }

    /// Every event recorded or pending for `query`, in order.
    pub fn drain_for(&mut self, query: &QueryId) -> Vec<QueryEventKind> {
        while let Ok(event) = self.events.try_recv() {
            self.seen.push(event);
        }
        let (mine, rest): (Vec<_>, Vec<_>) =
            self.seen.drain(..).partition(|e| &e.query_id == query);
        self.seen = rest;
        mine.into_iter().map(|e| e.kind).collect()
    }
}
