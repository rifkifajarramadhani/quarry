// Shared by the engine-level conformance checks (included, not a module
// file, so each test binary compiles its own copy).

use std::sync::Arc;
use std::time::Duration;

use dbcore_conformance::{Target, resident_bytes};
use dbcore_engine::{
    DriverRegistry, EngineConfig, ExecTarget, QueryEvent, QueryEventKind, QueryEventSink,
    ResultStore, SessionManager, StoreConfig,
};
use tokio::sync::mpsc;

struct Events(mpsc::UnboundedSender<QueryEvent>);

impl QueryEventSink for Events {
    fn emit(&self, event: QueryEvent) {
        let _ = self.0.send(event);
    }
}

pub struct CapReport {
    pub rows: u64,
    pub truncated: bool,
    /// Resident memory growth while the query ran, where measurable.
    pub rss_growth: Option<u64>,
}

/// Runs `sql` through a real engine with a 1M row cap and a 16 MiB memory
/// budget, spilling to a temporary directory.
pub async fn capped_scan(target: &Target, sql: &str) -> CapReport {
    let spill = tempfile::tempdir().expect("spill dir");
    let mut registry = DriverRegistry::new();
    registry.register(target.driver.clone());
    let store = Arc::new(ResultStore::new(StoreConfig {
        max_memory_bytes: 16 * 1024 * 1024,
        spill_root: spill.path().to_owned(),
        ..StoreConfig::default()
    }));
    let (tx, mut events) = mpsc::unbounded_channel();
    let engine = SessionManager::new(
        registry,
        store.clone(),
        Arc::new(Events(tx)),
        EngineConfig {
            max_rows: 1_000_000,
            ..EngineConfig::default()
        },
    );
    let session = engine
        .connect(target.config.clone(), target.credentials())
        .await
        .expect("connect")
        .session_id;
    let before = resident_bytes();
    let mut peak = before;
    let accepted = engine
        .execute_query(&session, sql, ExecTarget::Script)
        .expect("execute");
    let outcome = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let event = events.recv().await.expect("events");
            peak = peak.max(resident_bytes());
            if event.query_id != accepted.query_id {
                continue;
            }
            match event.kind {
                QueryEventKind::Finished { rows, truncated, result_id, .. } => {
                    break (rows, truncated, result_id);
                }
                QueryEventKind::Failed { error, .. } => panic!("capped scan failed: {error}"),
                _ => {}
            }
        }
    })
    .await
    .expect("the capped scan finished in time");
    let (rows, truncated, result_id) = outcome;
    let result_id = result_id.expect("a result");
    let last = store.fetch_rows(&result_id, rows - 1, 1).expect("last row");
    assert_eq!(last.rows.len(), 1);
    let stats = store.stats(&result_id).expect("stats");
    assert!(stats.disk_chunks > 0, "a 1M-row result spills: {stats:?}");
    engine.disconnect(&session).await.expect("disconnect");
    CapReport {
        rows,
        truncated,
        rss_growth: before.zip(peak).map(|(b, p)| p.saturating_sub(b)),
    }
}
