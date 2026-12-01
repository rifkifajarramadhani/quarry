//! SQLite conformance, against disposable database files.

use std::sync::Arc;

use dbcore_conformance::*;
use dbcore_domain::{CellValue, ConnectConfig, SchemaNodeKind, SqliteConfig};
use dbcore_driver_sqlite::SqliteDriver;

fn target(dir: &tempfile::TempDir) -> Target {
    Target {
        driver: Arc::new(SqliteDriver::new()),
        config: ConnectConfig::Sqlite(SqliteConfig {
            path: dir.path().join("conformance.db"),
            create_if_missing: true,
            read_only: false,
        }),
        password: None,
    }
}

/// A query that produces rows for as long as it is allowed to.
const MANY_ROWS: &str =
    "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n) SELECT x FROM n";
/// A query that computes for a long time before returning a row.
const LONG_RUNNING: &str = "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n \
                            WHERE x < 1000000000) SELECT count(*) FROM n";

#[tokio::test(flavor = "multi_thread")]
async fn basics_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let t = target(&dir);
    check_basics(&t).await;
    check_sql_error(&t, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn types_follow_storage_classes() {
    let dir = tempfile::tempdir().unwrap();
    let t = target(&dir);
    let mut conn = t.connect().await;
    check_types(
        conn.as_mut(),
        "SELECT 9007199254740993, 2.5, 'é', x'00ff', NULL",
        &[
            CellValue::Int(9_007_199_254_740_993),
            CellValue::Float(2.5),
            CellValue::Text("é".into()),
            CellValue::Bytes(vec![0x00, 0xff]),
            CellValue::Null,
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dml_early_stop_and_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let t = target(&dir);
    let mut conn = t.connect().await;
    run_ok(
        conn.as_mut(),
        "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)",
    )
    .await;
    check_dml(conn.as_mut(), "items").await;
    check_early_stop(conn.as_mut(), MANY_ROWS).await;
    check_cancel(conn.as_mut(), LONG_RUNNING).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn introspects_tables_columns_indexes_and_foreign_keys() {
    let dir = tempfile::tempdir().unwrap();
    let t = target(&dir);
    let mut conn = t.connect().await;
    run_ok(
        conn.as_mut(),
        "CREATE TABLE parent (id INTEGER PRIMARY KEY)",
    )
    .await;
    run_ok(
        conn.as_mut(),
        "CREATE TABLE child (id INTEGER, parent_id INTEGER NOT NULL REFERENCES parent (id))",
    )
    .await;
    run_ok(
        conn.as_mut(),
        "CREATE INDEX child_parent ON child (parent_id)",
    )
    .await;
    run_ok(conn.as_mut(), "CREATE VIEW v AS SELECT 1 AS x").await;

    let roots = introspect(conn.as_mut(), &[]).await;
    assert!(has_node(&roots, SchemaNodeKind::Table, "child"));
    assert!(has_node(&roots, SchemaNodeKind::View, "v"));
    let details = introspect(conn.as_mut(), &["child"]).await;
    assert!(has_node(&details, SchemaNodeKind::Column, "parent_id"));
    let index = details.iter().find(|n| n.name == "child_parent").unwrap();
    assert_eq!(index.kind, SchemaNodeKind::Index);
    assert_eq!(index.detail.as_deref(), Some("(parent_id)"));
    let fk = details
        .iter()
        .find(|n| n.kind == SchemaNodeKind::ForeignKey)
        .unwrap();
    assert_eq!(
        fk.detail.as_deref(),
        Some("FOREIGN KEY (parent_id) REFERENCES parent(id)")
    );
    let parent = introspect(conn.as_mut(), &["parent"]).await;
    assert_eq!(parent[0].detail.as_deref(), Some("INTEGER PRIMARY KEY"));
}

#[tokio::test(flavor = "multi_thread")]
async fn row_cap_bounds_memory_on_five_million_rows() {
    let dir = tempfile::tempdir().unwrap();
    let t = target(&dir);
    let report = engine::capped_scan(
        &t,
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 5000000) \
         SELECT x FROM n",
    )
    .await;
    assert!(report.truncated);
    assert_eq!(report.rows, 1_000_000);
    if let Some(growth) = report.rss_growth {
        assert!(
            growth < 256 * 1024 * 1024,
            "RSS grew by {} MiB",
            growth >> 20
        );
    }
}

mod engine {
    include!("support/engine.rs");
}
