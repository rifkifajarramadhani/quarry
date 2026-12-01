//! SQLite driver integration tests against disposable database files.

use std::path::Path;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dbcore_domain::{
    CellValue, ColumnMeta, ConnectConfig, Credentials, DatabaseDriver, DbConnection, ErrorCode,
    IntrospectQuery, ResultRow, RowSink, SchemaNodeKind, SinkError, SqliteConfig, Statement,
};
use dbcore_driver_sqlite::SqliteDriver;

/// Collects rows, optionally refusing more after `limit`.
#[derive(Default)]
struct VecSink {
    columns: Vec<ColumnMeta>,
    rows: Vec<ResultRow>,
    limit: Option<usize>,
}

#[async_trait]
impl RowSink for VecSink {
    async fn columns(&mut self, columns: Vec<ColumnMeta>) -> Result<(), SinkError> {
        self.columns = columns;
        Ok(())
    }

    async fn row(&mut self, row: ResultRow) -> Result<(), SinkError> {
        if self.limit.is_some_and(|limit| self.rows.len() >= limit) {
            return Err(SinkError::CapReached);
        }
        self.rows.push(row);
        Ok(())
    }
}

fn config(path: &Path, create: bool) -> ConnectConfig {
    ConnectConfig::Sqlite(SqliteConfig {
        path: path.to_path_buf(),
        create_if_missing: create,
        read_only: false,
    })
}

async fn open(dir: &tempfile::TempDir) -> Box<dyn DbConnection> {
    SqliteDriver::new()
        .connect(
            &config(&dir.path().join("test.db"), true),
            Credentials::none(),
        )
        .await
        .expect("open disposable database")
}

async fn run(conn: &mut Box<dyn DbConnection>, sql: &str) -> VecSink {
    let mut sink = VecSink::default();
    conn.execute_query(&Statement::new(sql), &mut sink)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    sink
}

#[tokio::test]
async fn maps_every_storage_class() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = open(&dir).await;
    run(
        &mut conn,
        "CREATE TABLE t (i INTEGER, r REAL, s TEXT, b BLOB, n NUMERIC, big INTEGER)",
    )
    .await;
    run(
        &mut conn,
        "INSERT INTO t VALUES (42, 2.5, 'héllo <b>', x'00ff', NULL, 9223372036854775807)",
    )
    .await;

    let sink = run(&mut conn, "SELECT i, r, s, b, n, big FROM t").await;
    let names: Vec<_> = sink.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["i", "r", "s", "b", "n", "big"]);
    assert_eq!(sink.columns[0].type_name.as_deref(), Some("INTEGER"));
    assert_eq!(
        sink.rows,
        vec![vec![
            CellValue::Int(42),
            CellValue::Float(2.5),
            CellValue::Text("héllo <b>".into()),
            CellValue::Bytes(vec![0x00, 0xff]),
            CellValue::Null,
            CellValue::Int(i64::MAX),
        ]]
    );
}

#[tokio::test]
async fn reports_affected_rows_and_empty_results() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = open(&dir).await;
    let mut sink = VecSink::default();
    let ddl = conn
        .execute_query(&Statement::new("CREATE TABLE t (x)"), &mut sink)
        .await
        .unwrap();
    assert!(!ddl.returns_rows);
    assert_eq!(ddl.rows_affected, Some(0));

    let insert = conn
        .execute_query(
            &Statement::new("INSERT INTO t VALUES (1), (2), (3)"),
            &mut sink,
        )
        .await
        .unwrap();
    assert_eq!(insert.rows_affected, Some(3));

    let select = conn
        .execute_query(&Statement::new("SELECT x FROM t WHERE x > 10"), &mut sink)
        .await
        .unwrap();
    assert!(select.returns_rows);
    assert_eq!(select.rows_returned, 0);
    assert_eq!(select.rows_affected, None);
}

#[tokio::test]
async fn maps_errors_to_stable_codes() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = open(&dir).await;
    let mut sink = VecSink::default();

    let err = conn
        .execute_query(&Statement::new("SELEC 1"), &mut sink)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SqlError);
    assert_eq!(err.position, Some(1), "{err:?}");

    let err = conn
        .execute_query(&Statement::new("SELECT * FROM missing_table"), &mut sink)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SqlError);
    assert!(err.message.contains("missing_table"), "{err:?}");

    let err = conn
        .execute_query(&Statement::new("SELECT 1; SELECT 2"), &mut sink)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SqlError);

    // The connection survives statement errors.
    assert_eq!(
        run(&mut conn, "SELECT 7").await.rows,
        vec![vec![CellValue::Int(7)]]
    );
}

#[tokio::test]
async fn refuses_to_create_a_missing_file_unless_asked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("typo.db");
    let err = SqliteDriver::new()
        .connect(&config(&path, false), Credentials::none())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SqlError);
    assert!(!path.exists());
}

#[tokio::test]
async fn read_only_profiles_reject_writes_in_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ro.db");
    let mut rw = SqliteDriver::new()
        .connect(&config(&path, true), Credentials::none())
        .await
        .unwrap();
    run(&mut rw, "CREATE TABLE t (x)").await;
    drop(rw);

    let ro_config = ConnectConfig::Sqlite(SqliteConfig {
        path,
        create_if_missing: false,
        read_only: true,
    });
    let mut ro = SqliteDriver::new()
        .connect(&ro_config, Credentials::none())
        .await
        .unwrap();
    let err = ro
        .execute_query(
            &Statement::new("INSERT INTO t VALUES (1)"),
            &mut VecSink::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SqlError, "{err:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_interrupts_a_long_running_query() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = open(&dir).await;
    let cancel = conn.cancel_handle();

    // Never-ending recursive CTE that yields no rows, so only an interrupt
    // can stop it.
    let endless = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) \
                   SELECT x FROM c WHERE x < 0";
    let started = Instant::now();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        cancel.cancel().await.unwrap();
        // A second cancel must be harmless.
        cancel.cancel().await.unwrap();
        cancel
    });

    let err = conn
        .execute_query(&Statement::new(endless), &mut VecSink::default())
        .await
        .unwrap_err();
    let cancel = canceller.await.unwrap();
    assert_eq!(err.code, ErrorCode::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(5));

    // Reusing the old handle must leave the connection and later work alone.
    cancel.cancel().await.unwrap();
    assert_eq!(
        run(&mut conn, "SELECT 1").await.rows,
        vec![vec![CellValue::Int(1)]]
    );
}

#[tokio::test]
async fn cancelling_before_sqlite_starts_prevents_a_write() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = open(&dir).await;
    run(&mut conn, "CREATE TABLE t (n INTEGER)").await;
    let cancel = conn.cancel_handle();
    cancel.cancel().await.unwrap();
    let error = conn
        .execute_query(
            &Statement::new("INSERT INTO t VALUES (1)"),
            &mut VecSink::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Cancelled);
    assert!(run(&mut conn, "SELECT n FROM t").await.rows.is_empty());
}

#[tokio::test]
async fn stops_reading_when_the_sink_refuses_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = open(&dir).await;
    let mut sink = VecSink {
        limit: Some(10),
        ..VecSink::default()
    };
    let err = conn
        .execute_query(
            &Statement::new(
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT x FROM c",
            ),
            &mut sink,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Cancelled);
    assert_eq!(sink.rows.len(), 10);
    assert_eq!(
        run(&mut conn, "SELECT 2").await.rows,
        vec![vec![CellValue::Int(2)]]
    );
}

#[tokio::test]
async fn introspects_tables_views_and_columns() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = open(&dir).await;
    run(
        &mut conn,
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
    )
    .await;
    run(&mut conn, "CREATE VIEW names AS SELECT name FROM users").await;

    let root = conn.introspect(IntrospectQuery::default()).await.unwrap();
    let summary: Vec<_> = root.iter().map(|n| (n.kind, n.name.as_str())).collect();
    assert_eq!(
        summary,
        [
            (SchemaNodeKind::View, "names"),
            (SchemaNodeKind::Table, "users")
        ]
    );

    let columns = conn
        .introspect(IntrospectQuery {
            path: vec!["users".into()],
        })
        .await
        .unwrap();
    let details: Vec<_> = columns
        .iter()
        .map(|n| (n.name.as_str(), n.detail.as_deref()))
        .collect();
    assert_eq!(
        details,
        [
            ("id", Some("INTEGER PRIMARY KEY")),
            ("name", Some("TEXT NOT NULL"))
        ]
    );
    conn.ping().await.unwrap();
}
