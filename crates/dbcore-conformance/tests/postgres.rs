//! PostgreSQL conformance. Needs `QUARRY_TEST_POSTGRES_URL`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dbcore_conformance::*;
use dbcore_domain::uuid::Uuid;
use dbcore_domain::{CellValue, ConnectConfig, NoticeSeverity, SchemaNodeKind};
use dbcore_driver_postgres::PostgresDriver;
use time::macros::{date, datetime, time};

fn target() -> Option<Target> {
    network_target(
        "QUARRY_TEST_POSTGRES_URL",
        Arc::new(PostgresDriver::new()),
        ConnectConfig::Postgres,
    )
}

macro_rules! pg_test {
    ($name:ident, |$t:ident| $body:expr) => {
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            let Some($t) = target() else { return };
            $body.await;
        }
    };
}

pg_test!(basics, |t| check_basics(&t));
pg_test!(timestamp_offsets_follow_the_session_zone, |t| async move {
    let mut conn = t.connect().await;
    run_ok(conn.as_mut(), "SET TIME ZONE 'America/New_York'").await;
    let result = run_ok(
        conn.as_mut(),
        "SELECT '2024-01-01 12:00:00Z'::timestamptz, '2024-07-01 12:00:00Z'::timestamptz",
    )
    .await;
    let [winter, summer] = result.rows[0].as_slice() else {
        panic!("expected two timestamps")
    };
    let (CellValue::TimestampTz(winter), CellValue::TimestampTz(summer)) = (winter, summer) else {
        panic!("expected timezone-aware timestamps");
    };
    assert_eq!(*winter, datetime!(2024-01-01 07:00 -5));
    assert_eq!(*summer, datetime!(2024-07-01 08:00 -4));
    assert_eq!(winter.offset().whole_hours(), -5);
    assert_eq!(summer.offset().whole_hours(), -4);
});

pg_test!(syntax_errors_keep_sqlstate_and_position, |t| async move {
    check_sql_error(&t, true).await;
    let mut conn = t.connect().await;
    let err = run(conn.as_mut(), "SELECT nope FROM pg_class")
        .await
        .unwrap_err();
    assert_eq!(err.sqlstate.as_deref(), Some("42703"));
    assert_eq!(err.position, Some(8));
});
pg_test!(
    connect_errors_map_to_stable_codes,
    |t| check_connect_errors(&t)
);

pg_test!(binary_types_keep_full_fidelity, |t| async move {
    let mut conn = t.connect().await;
    run_ok(conn.as_mut(), "DROP TYPE IF EXISTS pg_temp.mood").await;
    run_ok(
        conn.as_mut(),
        "CREATE TYPE pg_temp.mood AS ENUM ('happy', 'sad')",
    )
    .await;
    check_types(
        conn.as_mut(),
        "SELECT 12345678901234567890.0001::numeric, 9007199254740993::int8, true, \
         2.5::float8, 'é'::text, '2026-01-02 03:04:05.123456+07'::timestamptz, \
         '2026-01-02'::date, '03:04:05.5'::time, '2026-01-02 03:04:05'::timestamp, \
         'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid, '{\"a\":1}'::json, \
         '{\"b\": 2}'::jsonb, '\\x00ff'::bytea, ARRAY[1, 2, NULL]::int4[], \
         '1 day 02:00:00'::interval, '192.168.0.1/24'::inet, NULL::text, \
         'happy'::pg_temp.mood, 'NaN'::numeric, 'infinity'::timestamp",
        &[
            CellValue::Decimal("12345678901234567890.0001".into()),
            CellValue::Int(9_007_199_254_740_993),
            CellValue::Bool(true),
            CellValue::Float(2.5),
            CellValue::Text("é".into()),
            CellValue::TimestampTz(datetime!(2026-01-01 20:04:05.123456 UTC)),
            CellValue::Date(date!(2026 - 01 - 02)),
            CellValue::Time(time!(03:04:05.5)),
            CellValue::Timestamp(datetime!(2026-01-02 03:04:05)),
            CellValue::Uuid(Uuid::parse_str("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11").unwrap()),
            CellValue::Json("{\"a\":1}".into()),
            CellValue::Json("{\"b\": 2}".into()),
            CellValue::Bytes(vec![0x00, 0xff]),
            CellValue::Array(vec![CellValue::Int(1), CellValue::Int(2), CellValue::Null]),
            CellValue::Other {
                type_name: "interval".into(),
                text: "1 day 02:00:00".into(),
            },
            CellValue::Other {
                type_name: "inet".into(),
                text: "192.168.0.1/24".into(),
            },
            CellValue::Null,
            CellValue::Text("happy".into()),
            CellValue::Decimal("NaN".into()),
            CellValue::Other {
                type_name: "timestamp".into(),
                text: "infinity".into(),
            },
        ],
    )
    .await;
});

pg_test!(unknown_types_fall_back_to_server_text, |t| async move {
    let mut conn = t.connect().await;
    // `point` and `money` have no binary decoder, so the statement runs on
    // the simple protocol; known types still map by type.
    check_types(
        conn.as_mut(),
        "SELECT '(1,2)'::point, 12.50::numeric, 42::int4, int4range(1, 5), NULL::point",
        &[
            CellValue::Other {
                type_name: "point".into(),
                text: "(1,2)".into(),
            },
            CellValue::Decimal("12.50".into()),
            CellValue::Int(42),
            CellValue::Other {
                type_name: "int4range".into(),
                text: "[1,5)".into(),
            },
            CellValue::Null,
        ],
    )
    .await;
});

pg_test!(
    statements_that_cannot_be_prepared_still_run,
    |t| async move {
        let mut conn = t.connect().await;
        // Two statements in one text cannot be prepared; the simple protocol
        // runs them and keeps the first result.
        let out = run_ok(conn.as_mut(), "SELECT 1; SELECT 2").await;
        assert_eq!(out.rows, [vec![CellValue::Text("1".into())]]);
        assert_eq!(out.notices.len(), 1);
    }
);

pg_test!(dml_reports_affected_rows, |t| async move {
    let mut conn = t.connect().await;
    let table = scratch_name("pg_temp.dml");
    run_ok(
        conn.as_mut(),
        &format!("CREATE TABLE {table} (id int PRIMARY KEY, name text)"),
    )
    .await;
    check_dml(conn.as_mut(), &table).await;
});

pg_test!(notices_reach_the_sink, |t| async move {
    let mut conn = t.connect().await;
    let out = run_ok(
        conn.as_mut(),
        "DO $$ BEGIN RAISE NOTICE 'hello'; RAISE WARNING 'careful'; END $$",
    )
    .await;
    let notices: Vec<_> = out
        .notices
        .iter()
        .map(|n| (n.severity, n.message.as_str()))
        .collect();
    assert_eq!(
        notices,
        [
            (NoticeSeverity::Info, "hello"),
            (NoticeSeverity::Warning, "careful")
        ]
    );
});

pg_test!(early_stop_cancels_and_keeps_the_session, |t| async move {
    let mut conn = t.connect().await;
    check_early_stop(conn.as_mut(), "SELECT generate_series(1, 50000000)").await;
});

pg_test!(cancel_stops_the_query_on_the_server, |t| async move {
    let mut conn = t.connect().await;
    let mut observer = t.connect().await;
    let marker = scratch_name("cancel_marker");
    let sleep_sql = format!("SELECT pg_sleep(60), '{marker}'");
    check_cancel(conn.as_mut(), &sleep_sql).await;

    // Day-1 assertion: the backend no longer runs the query.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let out = run_ok(
            observer.as_mut(),
            &format!(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE state = 'active' AND query LIKE '%{marker}%' \
                 AND pid <> pg_backend_pid() AND query NOT LIKE '%pg_stat_activity%'"
            ),
        )
        .await;
        if out.rows == [vec![CellValue::Int(0)]] {
            break;
        }
        assert!(Instant::now() < deadline, "the query is still active");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
});

pg_test!(introspects_schemas_tables_and_details, |t| async move {
    let mut conn = t.connect().await;
    let schema = scratch_name("q_intro");
    run_ok(conn.as_mut(), &format!("CREATE SCHEMA {schema}")).await;
    run_ok(
        conn.as_mut(),
        &format!("CREATE TABLE {schema}.parent (id int PRIMARY KEY)"),
    )
    .await;
    run_ok(
        conn.as_mut(),
        &format!(
            "CREATE TABLE {schema}.child (id int, parent_id int NOT NULL \
             REFERENCES {schema}.parent (id))"
        ),
    )
    .await;
    run_ok(
        conn.as_mut(),
        &format!("CREATE INDEX child_parent ON {schema}.child (parent_id)"),
    )
    .await;
    run_ok(
        conn.as_mut(),
        &format!("CREATE VIEW {schema}.v AS SELECT 1 AS x"),
    )
    .await;

    let roots = introspect(conn.as_mut(), &[]).await;
    assert!(has_node(&roots, SchemaNodeKind::Schema, &schema));
    let tables = introspect(conn.as_mut(), &[&schema]).await;
    assert!(has_node(&tables, SchemaNodeKind::Table, "child"));
    assert!(has_node(&tables, SchemaNodeKind::View, "v"));
    let details = introspect(conn.as_mut(), &[&schema, "child"]).await;
    assert!(has_node(&details, SchemaNodeKind::Column, "parent_id"));
    assert!(has_node(&details, SchemaNodeKind::Index, "child_parent"));
    assert!(details.iter().any(|n| n.kind == SchemaNodeKind::ForeignKey));
    let parent = introspect(conn.as_mut(), &[&schema, "parent"]).await;
    let id = parent.iter().find(|n| n.name == "id").unwrap();
    assert_eq!(id.detail.as_deref(), Some("integer NOT NULL PRIMARY KEY"));

    run_ok(conn.as_mut(), &format!("DROP SCHEMA {schema} CASCADE")).await;
});

/// Day-1 assertion: 5M rows with a 1M cap stay within a memory budget and
/// end truncated, through the real engine and result store.
#[tokio::test(flavor = "multi_thread")]
async fn row_cap_bounds_memory_on_five_million_rows() {
    let Some(t) = target() else { return };
    let started = Instant::now();
    let report = engine::capped_scan(&t, "SELECT generate_series(1, 5000000)").await;
    eprintln!(
        "capped scan: {} rows, truncated {}, RSS growth {:?} MiB, {:?}",
        report.rows,
        report.truncated,
        report.rss_growth.map(|g| g / 1024 / 1024),
        started.elapsed()
    );
    assert!(report.truncated);
    assert_eq!(report.rows, 1_000_000);
    if let Some(growth) = report.rss_growth {
        assert!(
            growth < 256 * 1024 * 1024,
            "RSS grew by {} MiB",
            growth / 1024 / 1024
        );
    }
}

mod engine {
    include!("support/engine.rs");
}
