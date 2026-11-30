//! Engine behaviour with an in-memory `FakeDriver`: paging, cancellation,
//! the row cap, progress throttling, and session panic isolation.

mod support;

use std::time::Duration;

use dbcore_domain::{ErrorCode, Value};
use dbcore_engine::{
    EngineConfig, EngineError, ExecTarget, QueryEventKind, SessionId, SessionManager,
};
use support::{Harness, fake_config, harness};

async fn connect(h: &Harness) -> SessionId {
    h.manager
        .connect(fake_config(), Default::default())
        .await
        .expect("fake connect")
        .session_id
}

fn run(manager: &SessionManager, session: &SessionId, sql: &str) -> dbcore_engine::QueryId {
    manager
        .execute(session, sql, ExecTarget::Verbatim)
        .expect("query accepted")
        .query_id
}

fn ints(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter()
        .map(|r| match r[0] {
            Value::Int(i) => i,
            ref other => panic!("unexpected {other:?}"),
        })
        .collect()
}

fn error_code(kind: &QueryEventKind) -> ErrorCode {
    match kind {
        QueryEventKind::Failed { error, .. } => error.code,
        other => panic!("expected failure, got {other:?}"),
    }
}

#[tokio::test]
async fn pages_a_finished_result_across_chunks() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let query = run(&h.manager, &session, "rows 5000");

    let QueryEventKind::Finished {
        result_id: Some(result_id),
        rows,
        truncated,
        ..
    } = h.outcome(&query).await
    else {
        panic!("expected a row-returning finish");
    };
    assert_eq!(rows, 5000);
    assert!(!truncated);

    let page = h.results.fetch_rows(&result_id, 1000, 2000).unwrap();
    assert_eq!(ints(&page.rows), (1000..3000).collect::<Vec<_>>());
    assert_eq!(page.total_known, 5000);
    assert!(page.complete);

    let events = h.drain_for(&query);
    assert!(matches!(events.first(), Some(QueryEventKind::Started)));
    assert!(matches!(
        events.get(1),
        Some(QueryEventKind::Columns { .. })
    ));

    assert!(h.results.dispose(&result_id));
    assert!(matches!(
        h.results.fetch_rows(&result_id, 0, 1),
        Err(EngineError::ResultNotFound(_))
    ));
}

#[tokio::test]
async fn statements_without_rows_report_affected_counts() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let query = run(&h.manager, &session, "dml");
    assert!(matches!(
        h.outcome(&query).await,
        QueryEventKind::Finished {
            result_id: None,
            rows_affected: Some(3),
            ..
        }
    ));
    assert!(h.results.is_empty());

    let failing = run(&h.manager, &session, "fail");
    assert_eq!(error_code(&h.outcome(&failing).await), ErrorCode::SqlError);
}

#[tokio::test]
async fn execute_returns_before_the_query_finishes() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let query = run(&h.manager, &session, "block");
    h.wait_for(&query, |k| matches!(k, QueryEventKind::Started))
        .await;
    h.manager.cancel(&query).await.unwrap();
    h.outcome(&query).await;
}

#[tokio::test]
async fn cancel_stops_a_running_query_and_is_idempotent() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let query = run(&h.manager, &session, "block");
    h.wait_for(&query, |k| matches!(k, QueryEventKind::Started))
        .await;

    h.manager.cancel(&query).await.unwrap();
    h.manager.cancel(&query).await.unwrap();
    assert_eq!(error_code(&h.outcome(&query).await), ErrorCode::Cancelled);

    // Cancelling a finished or unknown query is a harmless no-op.
    h.manager.cancel(&query).await.unwrap();
    h.manager
        .cancel(&dbcore_engine::QueryId::generate())
        .await
        .unwrap();

    let next = run(&h.manager, &session, "rows 1");
    assert!(matches!(
        h.outcome(&next).await,
        QueryEventKind::Finished { rows: 1, .. }
    ));
}

#[tokio::test]
async fn cancelling_a_queued_query_leaves_the_running_one_alone() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let running = run(&h.manager, &session, "block");
    let queued = run(&h.manager, &session, "rows 3");
    h.wait_for(&running, |k| matches!(k, QueryEventKind::Started))
        .await;

    h.manager.cancel(&queued).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        h.drain_for(&running).is_empty(),
        "cancelling the queued query must not interrupt the running one"
    );

    h.manager.cancel(&running).await.unwrap();
    assert_eq!(error_code(&h.outcome(&running).await), ErrorCode::Cancelled);
    assert_eq!(error_code(&h.outcome(&queued).await), ErrorCode::Cancelled);
    assert!(
        !h.drain_for(&queued)
            .iter()
            .any(|k| matches!(k, QueryEventKind::Started)),
        "a cancelled queued query never starts"
    );
}

#[tokio::test]
async fn the_row_cap_truncates_instead_of_growing_without_bound() {
    let mut h = harness(EngineConfig {
        max_rows: 100,
        chunk_rows: 16,
        ..EngineConfig::default()
    });
    let session = connect(&h).await;
    let query = run(&h.manager, &session, "endless");
    let QueryEventKind::Finished {
        result_id: Some(result_id),
        rows,
        truncated,
        ..
    } = h.outcome(&query).await
    else {
        panic!("a capped query finishes");
    };
    assert_eq!(rows, 100);
    assert!(truncated);
    let page = h.results.fetch_rows(&result_id, 90, 50).unwrap();
    assert_eq!(ints(&page.rows), (90..100).collect::<Vec<_>>());
    assert!(page.complete && page.truncated);
}

#[tokio::test(start_paused = true)]
async fn progress_events_are_throttled() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    // 50 rows, 10 ms apart: 500 ms of virtual time.
    let query = run(&h.manager, &session, "slow 50 10");
    h.outcome(&query).await;

    let progress: Vec<Duration> = h
        .drain_for(&query)
        .into_iter()
        .filter_map(|k| match k {
            QueryEventKind::Progress { elapsed, .. } => Some(elapsed),
            _ => None,
        })
        .collect();
    assert!(
        (3..=5).contains(&progress.len()),
        "expected ~one event per 100 ms, got {progress:?}"
    );
    for pair in progress.windows(2) {
        assert!(
            pair[1] - pair[0] >= Duration::from_millis(100),
            "{progress:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn the_first_row_is_available_while_the_next_is_pending() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let query = run(&h.manager, &session, "slow 2 20");
    let event = h
        .wait_for(&query, |kind| {
            matches!(kind, QueryEventKind::Progress { .. })
        })
        .await;
    let QueryEventKind::Progress {
        result_id, rows, ..
    } = event
    else {
        panic!("expected first-row progress");
    };
    assert_eq!(rows, 1);
    let page = h.results.fetch_rows(&result_id, 0, 200).unwrap();
    assert_eq!(ints(&page.rows), [0]);
    assert!(!page.complete);
    h.outcome(&query).await;
}

#[tokio::test]
async fn a_panic_fails_only_its_own_session() {
    let mut h = harness(EngineConfig::default());
    let doomed = connect(&h).await;
    let healthy = connect(&h).await;

    let before = run(&h.manager, &doomed, "rows 2");
    let QueryEventKind::Finished {
        result_id: Some(old_result),
        ..
    } = h.outcome(&before).await
    else {
        panic!("expected rows");
    };

    let queued_behind = {
        let panicking = run(&h.manager, &doomed, "panic");
        let queued = run(&h.manager, &doomed, "rows 1");
        assert_eq!(
            error_code(&h.outcome(&panicking).await),
            ErrorCode::Internal
        );
        queued
    };
    assert_eq!(
        error_code(&h.outcome(&queued_behind).await),
        ErrorCode::SessionLost
    );

    assert!(matches!(
        h.manager.execute(&doomed, "rows 1", ExecTarget::Verbatim),
        Err(EngineError::SessionNotFound(_))
    ));
    assert!(matches!(
        h.results.fetch_rows(&old_result, 0, 1),
        Err(EngineError::ResultNotFound(_))
    ));

    let ok = run(&h.manager, &healthy, "rows 2");
    assert!(matches!(
        h.outcome(&ok).await,
        QueryEventKind::Finished { rows: 2, .. }
    ));
    assert_eq!(h.manager.session_count(), 1);
}

#[tokio::test]
async fn disconnect_cancels_work_and_frees_results() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let first = run(&h.manager, &session, "rows 10");
    let QueryEventKind::Finished {
        result_id: Some(result_id),
        ..
    } = h.outcome(&first).await
    else {
        panic!("expected rows");
    };
    let blocking = run(&h.manager, &session, "block");
    h.wait_for(&blocking, |k| matches!(k, QueryEventKind::Started))
        .await;

    h.manager.disconnect(&session).await.unwrap();
    assert_eq!(
        error_code(&h.outcome(&blocking).await),
        ErrorCode::Cancelled
    );
    assert!(h.results.fetch_rows(&result_id, 0, 1).is_err());
    assert!(matches!(
        h.manager.execute(&session, "rows 1", ExecTarget::Verbatim),
        Err(EngineError::SessionNotFound(_))
    ));
    h.manager.disconnect(&session).await.unwrap();
}

#[tokio::test]
async fn cursor_execution_runs_only_the_statement_under_the_cursor() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let sql = "rows 1;\nrows 4;\nrows 2";
    let accepted = h
        .manager
        .execute(&session, sql, ExecTarget::Cursor { byte_offset: 10 })
        .unwrap();
    assert_eq!(&sql[accepted.statement.clone()], "rows 4");
    assert!(matches!(
        h.outcome(&accepted.query_id).await,
        QueryEventKind::Finished { rows: 4, .. }
    ));
}

#[tokio::test]
async fn unknown_drivers_and_sessions_are_typed_errors() {
    let h = support::harness(EngineConfig::default());
    let missing = SessionId::generate();
    assert!(matches!(
        h.manager.execute(&missing, "rows 1", ExecTarget::Verbatim),
        Err(EngineError::SessionNotFound(_))
    ));

    let empty = SessionManager::new(
        dbcore_engine::DriverRegistry::new(),
        h.results.clone(),
        std::sync::Arc::new(support::ChannelEvents(
            tokio::sync::mpsc::unbounded_channel().0,
        )),
        EngineConfig::default(),
    );
    assert!(matches!(
        empty.connect(fake_config(), Default::default()).await,
        Err(EngineError::DriverUnavailable("sqlite"))
    ));
}
