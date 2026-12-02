//! Shared checks that every Quarry driver must pass.
//!
//! Each `tests/<engine>.rs` builds a [`Target`] for a real database and runs
//! the checks with engine-specific SQL. Network databases come from
//! environment variables (CI provides them as service containers):
//!
//! | Variable                    | Example                                              |
//! |-----------------------------|------------------------------------------------------|
//! | `QUARRY_TEST_POSTGRES_URL`  | `postgres://quarry:secret@127.0.0.1:55432/quarry`    |
//! | `QUARRY_TEST_MYSQL_URL`     | `mysql://quarry:secret@127.0.0.1:53306/quarry`       |
//! | `QUARRY_TEST_MARIADB_URL`   | `mysql://quarry:secret@127.0.0.1:53307/quarry`       |
//!
//! A missing variable skips that engine with a notice, unless
//! `QUARRY_REQUIRE_DATABASES=1`, which CI sets so a misconfigured job fails
//! instead of passing vacuously.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dbcore_domain::{
    CellValue, ColumnMeta, ConnectConfig, Credentials, DatabaseDriver, DbConnection, DbError,
    ErrorCode, IntrospectQuery, NetworkConfig, Notice, ResultRow, RowSink, SchemaNode,
    SchemaNodeKind, SecretString, SinkError, Statement, TlsConfig, TlsMode,
};

/// A database the suite runs against.
pub struct Target {
    pub driver: Arc<dyn DatabaseDriver>,
    pub config: ConnectConfig,
    pub password: Option<String>,
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("driver", &self.driver.kind())
            .field("config", &self.config)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl Target {
    pub fn credentials(&self) -> Credentials {
        self.password.clone().map_or_else(Credentials::none, |p| {
            Credentials::with_password(SecretString::from(p))
        })
    }

    pub async fn connect(&self) -> Box<dyn DbConnection> {
        self.driver
            .connect(&self.config, self.credentials())
            .await
            .unwrap_or_else(|err| panic!("connecting to the test database failed: {err}"))
    }

    /// The network settings, for targets that have them.
    pub fn network(&self) -> &NetworkConfig {
        match &self.config {
            ConnectConfig::Postgres(cfg) | ConnectConfig::Mysql(cfg) => cfg,
            ConnectConfig::Sqlite(_) => panic!("not a network target"),
        }
    }

    /// The same target with different network settings.
    pub fn with_network(&self, edit: impl FnOnce(&mut NetworkConfig)) -> ConnectConfig {
        let mut config = self.config.clone();
        if let ConnectConfig::Postgres(cfg) | ConnectConfig::Mysql(cfg) = &mut config {
            edit(cfg);
        }
        config
    }
}

/// Reads a `scheme://user:password@host:port/database` URL from `var`.
/// Returns `None` (after printing why) when the variable is unset and
/// databases are optional.
pub fn network_target(
    var: &str,
    driver: Arc<dyn DatabaseDriver>,
    wrap: fn(NetworkConfig) -> ConnectConfig,
) -> Option<Target> {
    let Ok(url) = std::env::var(var) else {
        assert!(
            std::env::var_os("QUARRY_REQUIRE_DATABASES").is_none(),
            "{var} is not set but QUARRY_REQUIRE_DATABASES is"
        );
        eprintln!("skipping: set {var} to run this conformance suite");
        return None;
    };
    let (_, rest) = url.split_once("://").expect("URL has a scheme");
    let (auth, rest) = rest.rsplit_once('@').expect("URL has user@host");
    let (user, password) = auth
        .split_once(':')
        .map_or((auth, None), |(u, p)| (u, Some(p.to_owned())));
    let (host_port, database) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = host_port.rsplit_once(':').expect("URL has a port");
    Some(Target {
        driver,
        config: wrap(NetworkConfig {
            host: host.to_owned(),
            port: port.parse().expect("numeric port"),
            user: user.to_owned(),
            database: (!database.is_empty()).then(|| database.to_owned()),
            // Test containers serve plaintext; TLS checks set their own mode.
            forward_address: None,
            read_only: false,
            tls: TlsConfig {
                mode: TlsMode::Disable,
                ..TlsConfig::default()
            },
        }),
        password,
    })
}

/// What a statement produced.
#[derive(Debug, Default)]
pub struct Collected {
    pub columns: Vec<ColumnMeta>,
    pub rows: Vec<ResultRow>,
    pub notices: Vec<Notice>,
}

/// Collects rows; optionally refuses the row after `stop_after` with
/// `stop_with`, like the engine's row cap.
#[derive(Debug, Default)]
pub struct CollectSink {
    pub out: Collected,
    pub stop_after: Option<(usize, SinkError)>,
}

#[async_trait]
impl RowSink for CollectSink {
    async fn columns(&mut self, columns: Vec<ColumnMeta>) -> Result<(), SinkError> {
        self.out.columns = columns;
        Ok(())
    }

    async fn row(&mut self, row: ResultRow) -> Result<(), SinkError> {
        if let Some((limit, reason)) = self.stop_after
            && self.out.rows.len() >= limit
        {
            return Err(reason);
        }
        self.out.rows.push(row);
        Ok(())
    }

    fn notice(&mut self, notice: Notice) {
        self.out.notices.push(notice);
    }
}

pub async fn run(conn: &mut dyn DbConnection, sql: &str) -> Result<Collected, DbError> {
    let mut sink = CollectSink::default();
    conn.execute_query(&Statement::new(sql), &mut sink).await?;
    Ok(sink.out)
}

pub async fn run_ok(conn: &mut dyn DbConnection, sql: &str) -> Collected {
    run(conn, sql)
        .await
        .unwrap_or_else(|err| panic!("{sql} failed: {err}"))
}

/// Runs `sql` and checks each value of its single row.
pub async fn check_types(conn: &mut dyn DbConnection, sql: &str, expected: &[CellValue]) {
    let out = run_ok(conn, sql).await;
    assert_eq!(out.rows.len(), 1, "{sql}");
    let row = &out.rows[0];
    assert_eq!(row.len(), expected.len(), "{sql}");
    for ((value, want), column) in row.iter().zip(expected).zip(&out.columns) {
        assert_eq!(value, want, "column {} of {sql}", column.name);
    }
}

/// The connection answers pings and reports its version.
pub async fn check_basics(target: &Target) {
    let mut conn = target.connect().await;
    assert!(!conn.server_version().is_empty());
    conn.ping().await.expect("ping");
    let out = run_ok(conn.as_mut(), "SELECT 1 AS one, 'two' AS two").await;
    let names: Vec<_> = out.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["one", "two"]);
    assert_eq!(
        out.rows,
        [vec![CellValue::Int(1), CellValue::Text("two".into())]]
    );
}

/// A syntax error maps to `SQL_ERROR` with a position (and the SQLSTATE
/// when the engine has one).
pub async fn check_sql_error(target: &Target, expect_sqlstate: bool) {
    let mut conn = target.connect().await;
    let err = run(conn.as_mut(), "SELEC 1")
        .await
        .expect_err("syntax error");
    assert_eq!(err.code, ErrorCode::SqlError, "{err}");
    if expect_sqlstate {
        assert!(err.sqlstate.is_some(), "{err:?}");
    }
    // The connection is still usable.
    run_ok(conn.as_mut(), "SELECT 1").await;
}

/// Wrong passwords and unreachable servers map to stable codes.
pub async fn check_connect_errors(target: &Target) {
    let wrong = target
        .driver
        .connect(
            &target.config,
            Credentials::with_password(SecretString::from("definitely-wrong-sentinel")),
        )
        .await
        .expect_err("a wrong password is rejected");
    assert_eq!(wrong.code, ErrorCode::AuthFailed, "{wrong}");
    assert!(!wrong.message.contains("definitely-wrong-sentinel"));

    // Port 1 on localhost refuses connections.
    let unreachable = target.with_network(|cfg| {
        cfg.host = "127.0.0.1".into();
        cfg.port = 1;
    });
    let err = target
        .driver
        .connect(&unreachable, target.credentials())
        .await
        .expect_err("nothing listens on port 1");
    assert_eq!(err.code, ErrorCode::Network, "{err}");

    // The test servers either lack TLS or use an untrusted certificate.
    let tls_verified = target.with_network(|cfg| cfg.tls.mode = TlsMode::VerifyFull);
    let err = target
        .driver
        .connect(&tls_verified, target.credentials())
        .await
        .expect_err("the server cannot provide verified TLS");
    assert_eq!(err.code, ErrorCode::Tls, "{err}");

    // `prefer` permits opportunistic TLS.
    let preferred = target.with_network(|cfg| cfg.tls.mode = TlsMode::Prefer);
    let mut conn = target
        .driver
        .connect(&preferred, target.credentials())
        .await
        .expect("prefer connects with opportunistic TLS");
    run_ok(conn.as_mut(), "SELECT 1").await;
}

/// DML reports affected rows; DDL and DML return no columns.
pub async fn check_dml(conn: &mut dyn DbConnection, table: &str) {
    let mut sink = CollectSink::default();
    let summary = conn
        .execute_query(
            &Statement::new(format!(
                "INSERT INTO {table} (id, name) VALUES (1, 'a'), (2, 'b')"
            )),
            &mut sink,
        )
        .await
        .expect("insert");
    assert_eq!(summary.rows_affected, Some(2));
    assert!(!summary.returns_rows);
    let summary = conn
        .execute_query(
            &Statement::new(format!("UPDATE {table} SET name = 'c' WHERE id = 2")),
            &mut CollectSink::default(),
        )
        .await
        .expect("update");
    assert_eq!(summary.rows_affected, Some(1));
}

/// Stopping the sink early ends the statement promptly, cancels server-side
/// work, and leaves the connection usable for the next statement.
pub async fn check_early_stop(conn: &mut dyn DbConnection, many_rows_sql: &str) {
    let mut sink = CollectSink {
        stop_after: Some((1000, SinkError::CapReached)),
        ..CollectSink::default()
    };
    let started = Instant::now();
    let err = conn
        .execute_query(&Statement::new(many_rows_sql), &mut sink)
        .await
        .expect_err("the sink stopped the read");
    assert_eq!(sink.out.rows.len(), 1000);
    assert_eq!(err.code, ErrorCode::Cancelled, "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "stopping took {:?}",
        started.elapsed()
    );
    // A stale cancel must not hit the next statement.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let out = run_ok(conn, "SELECT 42").await;
    assert_eq!(out.rows, [vec![CellValue::Int(42)]]);
}

/// Cancelling from another task stops a long statement; the connection
/// stays usable. Returns how long the cancel took.
pub async fn check_cancel(conn: &mut dyn DbConnection, sleep_sql: &str) -> Duration {
    let handle = conn.cancel_handle();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let started = Instant::now();
        handle.cancel().await.expect("cancel request");
        // Repeated cancels are harmless.
        handle.cancel().await.expect("repeat cancel");
        started
    });
    let err = run(conn, sleep_sql).await.expect_err("cancelled");
    let requested = canceller.await.expect("canceller");
    let took = requested.elapsed();
    assert_eq!(err.code, ErrorCode::Cancelled, "{err}");
    assert!(took < Duration::from_secs(2), "cancel took {took:?}");
    // The next statement is not cancelled by the old handle.
    tokio::time::sleep(Duration::from_millis(200)).await;
    run_ok(conn, "SELECT 1").await;
    took
}

/// Children of an introspection path, by kind and name.
pub async fn introspect(conn: &mut dyn DbConnection, path: &[&str]) -> Vec<SchemaNode> {
    conn.introspect(IntrospectQuery {
        path: path.iter().map(|s| (*s).to_owned()).collect(),
    })
    .await
    .unwrap_or_else(|err| panic!("introspecting {path:?} failed: {err}"))
}

pub fn has_node(nodes: &[SchemaNode], kind: SchemaNodeKind, name: &str) -> bool {
    nodes.iter().any(|n| n.kind == kind && n.name == name)
}

/// Resident set size of this process in bytes (Linux only).
#[must_use]
pub fn resident_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4096)
}

/// A unique name for a scratch table, so parallel runs never collide.
#[must_use]
pub fn scratch_name(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!("{prefix}_{}_{nanos}", std::process::id())
}

/// Verifies server enforcement directly through the driver. A disposable
/// target provides a writable schema for this probe.
pub async fn check_network_read_only(target: &Target) {
    let target = Target {
        config: target.with_network(|cfg| cfg.read_only = true),
        driver: target.driver.clone(),
        password: target.password.clone(),
    };
    let mut reader = target.connect().await;
    run_ok(reader.as_mut(), "SELECT 1").await;
    let error = run(
        reader.as_mut(),
        "CREATE TABLE quarry_read_only_probe (id INT)",
    )
    .await
    .expect_err("database must reject the write");
    assert_eq!(error.sqlstate.as_deref(), Some("25006"), "{error}");
}
