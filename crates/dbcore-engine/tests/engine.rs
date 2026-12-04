//! Engine behaviour with an in-memory `FakeDriver`: paging, cancellation,
//! the row cap, disk spill, LRU eviction, progress throttling, and session
//! panic isolation.

mod support;

use std::sync::atomic::Ordering;
use std::time::Duration;

use dbcore_domain::{CellValue, ErrorCode};
use dbcore_engine::{
    EngineConfig, EngineError, ExecTarget, QueryEventKind, SessionId, SessionManager, StoreConfig,
};
use support::{Harness, fake_config, harness, harness_with_store};

async fn connect(h: &Harness) -> SessionId {
    h.manager
        .connect(fake_config(), Default::default())
        .await
        .expect("fake connect")
        .session_id
}

fn run(manager: &SessionManager, session: &SessionId, sql: &str) -> dbcore_engine::QueryId {
    manager
        .execute_query(session, sql, ExecTarget::Script)
        .expect("query accepted")
        .query_id
}

fn ints(rows: &[Vec<CellValue>]) -> Vec<i64> {
    rows.iter()
        .map(|r| match r[0] {
            CellValue::Int(i) => i,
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
        Some(QueryEventKind::StatementStarted { statement: 0, .. })
    ));
    assert!(matches!(
        events.get(2),
        Some(QueryEventKind::Columns { statement: 0, .. })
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
    h.manager.cancel_query(&query).await.unwrap();
    h.outcome(&query).await;
}

#[tokio::test]
async fn cancel_stops_a_running_query_and_is_idempotent() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let query = run(&h.manager, &session, "block");
    h.wait_for(&query, |k| matches!(k, QueryEventKind::Started))
        .await;

    h.manager.cancel_query(&query).await.unwrap();
    h.manager.cancel_query(&query).await.unwrap();
    assert_eq!(error_code(&h.outcome(&query).await), ErrorCode::Cancelled);

    // Cancelling a finished or unknown query is a harmless no-op.
    h.manager.cancel_query(&query).await.unwrap();
    h.manager
        .cancel_query(&dbcore_engine::QueryId::generate())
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
    h.wait_for(&running, |k| {
        matches!(k, QueryEventKind::StatementStarted { .. })
    })
    .await;
    h.drain_for(&running);

    h.manager.cancel_query(&queued).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        h.drain_for(&running).is_empty(),
        "cancelling the queued query must not interrupt the running one"
    );

    h.manager.cancel_query(&running).await.unwrap();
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
    assert_eq!(
        h.driver.cancels.load(Ordering::SeqCst),
        1,
        "reaching the cap cancels the statement on the server"
    );
}

fn spill_store(root: &std::path::Path, chunk_rows: usize, max_memory_bytes: usize) -> StoreConfig {
    StoreConfig {
        chunk_rows,
        max_memory_bytes,
        max_results: 20,
        spill_root: root.to_owned(),
    }
}

/// Files in this process's spill directory, excluding its lock file.
fn spill_files(root: &std::path::Path) -> usize {
    root.read_dir()
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|dir| dir.path().read_dir().into_iter().flatten().flatten())
        .filter(|f| f.file_name() != "lock")
        .count()
}

#[tokio::test]
async fn large_results_spill_to_disk_within_the_memory_budget() {
    let root = tempfile::tempdir().unwrap();
    let budget = 64 * 1024;
    let mut h = harness_with_store(
        EngineConfig {
            chunk_rows: 256,
            ..EngineConfig::default()
        },
        spill_store(root.path(), 256, budget),
    );
    let session = connect(&h).await;
    let query = run(&h.manager, &session, "rows 50000");
    let QueryEventKind::Finished {
        result_id: Some(result_id),
        rows,
        ..
    } = h.outcome(&query).await
    else {
        panic!("expected rows");
    };
    assert_eq!(rows, 50_000);

    let stats = h.results.stats(&result_id).unwrap();
    assert!(stats.disk_chunks > 100, "{stats:?}");
    assert!(stats.memory_chunks > 0, "the first chunks stay in memory");
    assert!(h.results.memory_bytes() <= budget, "memory stays in budget");

    // Pages from the memory prefix, the spilled middle, and the tail.
    for offset in [0_u64, 30_000, 49_900] {
        let page = h.results.fetch_rows(&result_id, offset, 200).unwrap();
        let start = i64::try_from(offset).unwrap();
        let expected: Vec<i64> = (start..(start + 200).min(50_000)).collect();
        assert_eq!(ints(&page.rows), expected);
    }

    assert_eq!(spill_files(root.path()), 1);
    h.manager.disconnect(&session).await.unwrap();
    assert_eq!(
        spill_files(root.path()),
        0,
        "disconnect removes spill files"
    );
    assert_eq!(h.results.memory_bytes(), 0);
}

#[tokio::test]
async fn a_spill_failure_fails_the_query_and_stops_the_driver() {
    let root = tempfile::tempdir().unwrap();
    // A regular file where the spill directory should go.
    let blocked = root.path().join("not-a-dir");
    std::fs::write(&blocked, b"").unwrap();
    let mut h = harness_with_store(
        EngineConfig {
            chunk_rows: 16,
            ..EngineConfig::default()
        },
        spill_store(&blocked, 16, 0),
    );
    let session = connect(&h).await;
    let query = run(&h.manager, &session, "endless");
    let outcome = h.outcome(&query).await;
    assert_eq!(error_code(&outcome), ErrorCode::Internal);
    let QueryEventKind::Failed { error, .. } = outcome else {
        unreachable!()
    };
    assert!(error.message.contains("spill"), "{}", error.message);
    assert!(h.results.is_empty(), "the partial result is discarded");
}

#[tokio::test]
async fn old_results_are_evicted_beyond_the_result_limit() {
    let root = tempfile::tempdir().unwrap();
    let mut h = harness_with_store(
        EngineConfig::default(),
        StoreConfig {
            max_results: 2,
            ..spill_store(root.path(), 1024, usize::MAX)
        },
    );
    let session = connect(&h).await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        let query = run(&h.manager, &session, "rows 3");
        let QueryEventKind::Finished {
            result_id: Some(id),
            ..
        } = h.outcome(&query).await
        else {
            panic!("expected rows");
        };
        ids.push(id);
    }
    assert!(matches!(
        h.results.fetch_rows(&ids[0], 0, 1),
        Err(EngineError::ResultNotFound(_))
    ));
    assert!(h.results.fetch_rows(&ids[1], 0, 1).is_ok());
    assert!(h.results.fetch_rows(&ids[2], 0, 1).is_ok());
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
        h.manager
            .execute_query(&doomed, "rows 1", ExecTarget::Script),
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
        h.manager
            .execute_query(&session, "rows 1", ExecTarget::Script),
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
        .execute_query(&session, sql, ExecTarget::Cursor { byte_offset: 10 })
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
        h.manager
            .execute_query(&missing, "rows 1", ExecTarget::Script),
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

/// Every `StatementDone` of a query, as (statement, result, rows, error code).
fn statement_outcomes(events: &[QueryEventKind]) -> Vec<(usize, bool, u64, Option<ErrorCode>)> {
    events
        .iter()
        .filter_map(|k| match k {
            QueryEventKind::StatementDone {
                statement,
                result_id,
                rows,
                error,
                ..
            } => Some((
                *statement,
                result_id.is_some(),
                *rows,
                error.as_ref().map(|e| e.code),
            )),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn scripts_run_statements_in_order_with_a_result_each() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let accepted = h
        .manager
        .execute_query(&session, "rows 2; dml;\nrows 3", ExecTarget::Script)
        .unwrap();
    assert_eq!(accepted.statements, [0..6, 8..11, 13..19]);
    assert_eq!(accepted.statement, 0..19);
    let QueryEventKind::Finished {
        result_id: Some(last),
        rows,
        rows_affected,
        truncated,
        ..
    } = h.outcome(&accepted.query_id).await
    else {
        panic!("expected the script to finish");
    };
    assert_eq!((rows, rows_affected, truncated), (3, Some(3), false));
    assert_eq!(h.results.fetch_rows(&last, 0, 10).unwrap().rows.len(), 3);

    let events = h.drain_for(&accepted.query_id);
    assert_eq!(
        statement_outcomes(&events),
        [(0, true, 2, None), (1, false, 0, None), (2, true, 3, None)]
    );
    let results: Vec<_> = events
        .iter()
        .filter_map(|k| match k {
            QueryEventKind::Columns { statement, .. } => Some(*statement),
            _ => None,
        })
        .collect();
    assert_eq!(results, [0, 2], "one result per row-returning statement");
    assert_eq!(h.results.len(), 2);
}

#[tokio::test]
async fn a_failing_statement_stops_the_script() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let query = run(&h.manager, &session, "rows 1; fail; rows 2");
    let QueryEventKind::Failed {
        error, statement, ..
    } = h.outcome(&query).await
    else {
        panic!("expected failure");
    };
    assert_eq!((error.code, statement), (ErrorCode::SqlError, Some(1)));
    let events = h.drain_for(&query);
    assert_eq!(
        statement_outcomes(&events),
        [(0, true, 1, None), (1, false, 0, Some(ErrorCode::SqlError))]
    );
    assert!(
        !events
            .iter()
            .any(|k| matches!(k, QueryEventKind::StatementStarted { statement: 2, .. })),
        "statements after the failure never start"
    );
}

#[tokio::test]
async fn cancel_stops_the_script_and_skips_the_rest() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let query = run(&h.manager, &session, "rows 1; block; rows 2");
    h.wait_for(&query, |k| {
        matches!(k, QueryEventKind::StatementStarted { statement: 1, .. })
    })
    .await;
    h.manager.cancel_query(&query).await.unwrap();
    let QueryEventKind::Failed {
        error, statement, ..
    } = h.outcome(&query).await
    else {
        panic!("expected cancellation");
    };
    assert_eq!((error.code, statement), (ErrorCode::Cancelled, Some(1)));
    let events = h.drain_for(&query);
    assert!(
        !events
            .iter()
            .any(|k| matches!(k, QueryEventKind::StatementStarted { statement: 2, .. }))
    );
}

#[tokio::test]
async fn a_truncated_statement_does_not_stop_the_script() {
    let mut h = harness(EngineConfig {
        max_rows: 5,
        ..EngineConfig::default()
    });
    let session = connect(&h).await;
    let query = run(&h.manager, &session, "endless; rows 2");
    let QueryEventKind::Finished {
        rows, truncated, ..
    } = h.outcome(&query).await
    else {
        panic!("expected the script to finish");
    };
    assert_eq!((rows, truncated), (2, true));
    let events = h.drain_for(&query);
    assert_eq!(
        statement_outcomes(&events),
        [(0, true, 5, None), (1, true, 2, None)]
    );
}

#[tokio::test]
async fn introspect_runs_while_query_blocks_and_aborts_on_disconnect() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let query = run(&h.manager, &session, "block");
    h.wait_for(&query, |k| matches!(k, QueryEventKind::Started))
        .await;

    // Schema browsing must not block behind a running query.
    let nodes = h
        .manager
        .introspect(&session, dbcore_domain::IntrospectQuery::default())
        .await
        .expect("introspect while blocked");
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].name, "users");

    // An in-flight introspection wakes immediately when the session disconnects.
    let manager = std::sync::Arc::new(h.manager);
    let introspect_manager = manager.clone();
    let introspect_session = session.clone();
    let pending = tokio::spawn(async move {
        introspect_manager
            .introspect(
                &introspect_session,
                dbcore_domain::IntrospectQuery::Path(vec!["slow_introspect".into()]),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    manager.disconnect(&session).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), pending)
        .await
        .expect("introspect did not abort on disconnect")
        .expect("join");
    assert!(matches!(result, Err(EngineError::SessionNotFound(_))));
}

#[tokio::test]
async fn prepared_execution_submitted_after_disconnect_fails_cleanly() {
    let mut h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let prepared = h
        .manager
        .prepare_query(&session, "rows 1", ExecTarget::Script)
        .expect("prepare");
    let query_id = prepared.accepted().query_id.clone();

    h.manager.disconnect(&session).await.unwrap();
    prepared.submit();

    let outcome = h.outcome(&query_id).await;
    assert_eq!(error_code(&outcome), ErrorCode::SessionLost);
}

#[tokio::test]
async fn test_connection_pings_and_closes_without_registering_a_session() {
    let h = harness(EngineConfig::default());
    let info = h
        .manager
        .test_connection(fake_config(), Default::default())
        .await
        .expect("test connection");
    assert!(!info.server_version.is_empty());
    assert!(!info.tls_active);
    assert_eq!(h.manager.session_count(), 0);
}

fn keyed(sql: &str, expected_rows: Option<u64>) -> dbcore_domain::ParameterizedStatement {
    dbcore_domain::ParameterizedStatement {
        sql: sql.into(),
        params: Vec::new(),
        expected_rows,
    }
}

#[tokio::test]
async fn edit_batches_roll_back_when_a_keyed_row_is_missing() {
    let h = harness(EngineConfig::default());
    let session = connect(&h).await;
    let counts = h
        .manager
        .execute_dml_batch(
            &session,
            vec![keyed("matched 1", Some(1)), keyed("matched 7", None)],
        )
        .await
        .expect("matching batch");
    assert_eq!(counts, [1, 7]);
    assert_eq!(
        std::mem::take(&mut *h.driver.log.lock().expect("log")),
        ["BEGIN", "matched 1", "matched 7", "COMMIT"]
    );

    let error = h
        .manager
        .execute_dml_batch(
            &session,
            vec![keyed("matched 1", Some(1)), keyed("matched 0", Some(1))],
        )
        .await
        .expect_err("a vanished row must fail the batch");
    let EngineError::Db(error) = error else {
        panic!("expected a database error, got {error:?}");
    };
    assert_eq!(error.code, ErrorCode::SqlError);
    assert!(error.message.contains("edit 2 matched 0 rows"), "{error:?}");
    assert_eq!(
        *h.driver.log.lock().expect("log"),
        ["BEGIN", "matched 1", "matched 0", "ROLLBACK"]
    );
}
