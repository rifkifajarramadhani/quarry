//! Opt-in standalone driver checks. Requires a local Docker daemon.

use std::{sync::Arc, time::Duration};

use dbcore_conformance::{Target, check_basics, check_connect_errors, check_sql_error};
use dbcore_domain::{
    ConnectConfig, DatabaseDriver, IntrospectQuery, NetworkConfig, TlsConfig, TlsMode,
};
use dbcore_driver_mysql::MysqlDriver;
use dbcore_driver_postgres::PostgresDriver;
use testcontainers::{
    CopyTargetOptions, GenericImage, ImageExt, core::IntoContainerPort, runners::AsyncRunner,
};

const USER: &str = "quarry";
const PASSWORD: &str = "disposable";
const DATABASE: &str = "quarry";

async fn verify(
    image: &str,
    tag: &str,
    container_port: u16,
    env_prefix: &str,
    driver: Arc<dyn DatabaseDriver>,
    wrap: fn(NetworkConfig) -> ConnectConfig,
) {
    let fixture = GenericImage::new(image, tag)
        .with_exposed_port(container_port.tcp())
        .with_env_var(format!("{env_prefix}_USER"), USER)
        .with_env_var(format!("{env_prefix}_PASSWORD"), PASSWORD)
        .with_env_var(
            if env_prefix == "POSTGRES" {
                "POSTGRES_DB"
            } else {
                "MYSQL_DATABASE"
            },
            DATABASE,
        )
        .with_env_var("MYSQL_ROOT_PASSWORD", "disposable-root");
    let container = if env_prefix == "MYSQL" {
        fixture
            .with_cmd(["--innodb-rollback-on-timeout=ON"])
            .start()
            .await
    } else {
        fixture.start().await
    }
    .expect("start fixture container");
    let target = Target {
        driver,
        config: wrap(NetworkConfig {
            host: container
                .get_host()
                .await
                .expect("fixture host")
                .to_string(),
            port: container
                .get_host_port_ipv4(container_port.tcp())
                .await
                .expect("fixture port"),
            user: USER.into(),
            database: Some(DATABASE.into()),
            forward_address: None,
            read_only: false,
            tls: TlsConfig {
                mode: TlsMode::Disable,
                ..TlsConfig::default()
            },
        }),
        password: Some(PASSWORD.into()),
    };
    wait_for_fixture(&target).await;
    check_basics(&target).await;
    dbcore_conformance::check_network_read_only(&target).await;
    check_manual_transactions(&target, env_prefix == "MYSQL").await;
    check_sql_error(&target, true).await;
    check_connect_errors(&target).await;
    let mut conn = target.connect().await;
    assert!(
        !conn
            .introspect(IntrospectQuery::default())
            .await
            .expect("root metadata")
            .is_empty()
    );
    if image == "mysql" {
        let directory = tempfile::tempdir().expect("MySQL CA directory");
        let ca = directory.path().join("mysql-ca.pem");
        container
            .copy_file_from("/var/lib/mysql/ca.pem", ca.clone())
            .await
            .expect("copy the fixture's generated CA");
        mysql_tls_modes(&target, &ca).await;
    }
}

async fn check_manual_transactions(target: &Target, rolls_back_on_timeout: bool) {
    use dbcore_conformance::run_ok;
    use dbcore_domain::CellValue;
    use dbcore_engine::{
        DriverRegistry, EngineConfig, ExecTarget, QueryEvent, QueryEventKind, QueryEventSink,
        ResultStore, SessionId, SessionManager, StoreConfig, TransactionAction,
    };

    struct Events(tokio::sync::mpsc::UnboundedSender<QueryEvent>);
    impl QueryEventSink for Events {
        fn emit(&self, event: QueryEvent) {
            let _ = self.0.send(event);
        }
    }

    let mut observer = target.connect().await;
    run_ok(
        observer.as_mut(),
        "CREATE TABLE quarry_transaction_probe (n INT)",
    )
    .await;
    let mut registry = DriverRegistry::new();
    registry.register(target.driver.clone());
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let store = Arc::new(ResultStore::new(StoreConfig::default()));
    let engine = SessionManager::new(
        registry,
        store,
        Arc::new(Events(tx)),
        EngineConfig::default(),
    );
    let id = engine
        .connect(target.config.clone(), target.credentials())
        .await
        .expect("manual session")
        .session_id;
    async fn run(
        engine: &SessionManager,
        id: &SessionId,
        events: &mut tokio::sync::mpsc::UnboundedReceiver<QueryEvent>,
        sql: &str,
    ) -> QueryEventKind {
        let query = engine
            .execute_query(id, sql, ExecTarget::Script)
            .expect("queue statement");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = events.recv().await.expect("query event");
                if event.query_id == query.query_id
                    && matches!(
                        event.kind,
                        QueryEventKind::Finished { .. } | QueryEventKind::Failed { .. }
                    )
                {
                    return event.kind;
                }
            }
        })
        .await
        .expect("statement finished")
    }
    for (value, action) in [
        (1, TransactionAction::Rollback),
        (2, TransactionAction::Commit),
    ] {
        engine
            .queue_transaction(&id, TransactionAction::Begin)
            .expect("queue begin")
            .await
            .expect("begin");
        let outcome = run(
            &engine,
            &id,
            &mut events,
            &format!("INSERT INTO quarry_transaction_probe VALUES ({value})"),
        )
        .await;
        assert!(
            matches!(outcome, QueryEventKind::Finished { .. }),
            "{outcome:?}"
        );
        assert!(
            run_ok(observer.as_mut(), "SELECT n FROM quarry_transaction_probe")
                .await
                .rows
                .is_empty()
        );
        engine
            .queue_transaction(&id, action)
            .expect("queue transaction outcome")
            .await
            .expect("finish transaction");
    }
    let committed = run_ok(observer.as_mut(), "SELECT n FROM quarry_transaction_probe").await;
    assert_eq!(committed.rows, [vec![CellValue::Int(2)]]);
    if rolls_back_on_timeout {
        let outcome = run(
            &engine,
            &id,
            &mut events,
            "SET SESSION innodb_lock_wait_timeout = 1",
        )
        .await;
        assert!(
            matches!(outcome, QueryEventKind::Finished { .. }),
            "{outcome:?}"
        );
        // Use a primary key so a lock on row 2 does not block inserting row 3.
        run_ok(
            observer.as_mut(),
            "ALTER TABLE quarry_transaction_probe ADD PRIMARY KEY (n)",
        )
        .await;
        run_ok(observer.as_mut(), "START TRANSACTION").await;
        run_ok(
            observer.as_mut(),
            "SELECT n FROM quarry_transaction_probe WHERE n = 2 FOR UPDATE",
        )
        .await;
        engine
            .queue_transaction(&id, TransactionAction::Begin)
            .expect("queue begin")
            .await
            .expect("begin");
        let outcome = run(
            &engine,
            &id,
            &mut events,
            "INSERT INTO quarry_transaction_probe VALUES (3)",
        )
        .await;
        assert!(
            matches!(outcome, QueryEventKind::Finished { .. }),
            "{outcome:?}"
        );
        let outcome = run(
            &engine,
            &id,
            &mut events,
            "UPDATE quarry_transaction_probe SET n = 4 WHERE n = 2",
        )
        .await;
        assert!(
            matches!(outcome, QueryEventKind::Failed { error, .. } if error.code == dbcore_domain::ErrorCode::Timeout)
        );
        run_ok(observer.as_mut(), "ROLLBACK").await;
        assert!(
            engine
                .queue_transaction(&id, TransactionAction::Commit)
                .expect("queue commit")
                .await
                .is_err()
        );
        let outcome = run(
            &engine,
            &id,
            &mut events,
            "INSERT INTO quarry_transaction_probe VALUES (5)",
        )
        .await;
        assert!(
            matches!(outcome, QueryEventKind::Failed { .. }),
            "{outcome:?}"
        );
        engine
            .queue_transaction(&id, TransactionAction::Rollback)
            .expect("queue rollback")
            .await
            .expect("rollback");
        let outcome = run(
            &engine,
            &id,
            &mut events,
            "INSERT INTO quarry_transaction_probe VALUES (6)",
        )
        .await;
        assert!(
            matches!(outcome, QueryEventKind::Finished { .. }),
            "{outcome:?}"
        );
        let rows = run_ok(
            observer.as_mut(),
            "SELECT n FROM quarry_transaction_probe ORDER BY n",
        )
        .await;
        assert_eq!(
            rows.rows,
            [vec![CellValue::Int(2)], vec![CellValue::Int(6)]]
        );
    }
    engine.disconnect(&id).await.expect("close manual session");
    run_ok(observer.as_mut(), "DROP TABLE quarry_transaction_probe").await;
}

async fn mysql_tls_modes(target: &Target, ca: &std::path::Path) {
    use dbcore_conformance::run_ok;
    use dbcore_domain::{CellValue, ErrorCode};

    for mode in [
        TlsMode::Disable,
        TlsMode::Prefer,
        TlsMode::Require,
        TlsMode::VerifyCa,
    ] {
        let config = target.with_network(|config| {
            config.tls.mode = mode;
            if mode == TlsMode::VerifyCa {
                config.tls.ca_file = Some(ca.to_owned());
            }
        });
        let mut conn = target
            .driver
            .connect(&config, target.credentials())
            .await
            .unwrap_or_else(|error| panic!("{mode:?} connection: {error}"));
        let status = run_ok(conn.as_mut(), "SHOW SESSION STATUS LIKE 'Ssl_cipher'").await;
        let [_, CellValue::Text(cipher)] = status.rows[0].as_slice() else {
            panic!("expected the connection cipher status");
        };
        assert_eq!(cipher.is_empty(), mode == TlsMode::Disable);
    }
    let untrusted = target.with_network(|config| config.tls.mode = TlsMode::VerifyCa);
    let error = target
        .driver
        .connect(&untrusted, target.credentials())
        .await
        .expect_err("verify-ca should reject an untrusted issuer");
    assert_eq!(error.code, ErrorCode::Tls);
    let bad_name = target.with_network(|config| {
        config.host = "127.0.0.1".into();
        config.tls.mode = TlsMode::VerifyFull;
        config.tls.ca_file = Some(ca.to_owned());
    });
    let error = target
        .driver
        .connect(&bad_name, target.credentials())
        .await
        .expect_err("verify-full should reject an IP missing from the fixture certificate");
    assert_eq!(error.code, ErrorCode::Tls);
}

async fn wait_for_fixture(target: &Target) {
    // During first startup the entrypoint can start a socket-only instance.
    // Wait for the final instance to accept the fixture user over TCP.
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if target
                .driver
                .connect(&target.config, target.credentials())
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("fixture became ready");
}

#[tokio::test]
#[ignore = "starts a disposable Docker container"]
async fn postgres() {
    verify(
        "postgres",
        "17-alpine",
        5432,
        "POSTGRES",
        Arc::new(PostgresDriver::new()),
        ConnectConfig::Postgres,
    )
    .await;
}

#[tokio::test]
#[ignore = "starts a disposable Docker container"]
async fn mysql() {
    verify(
        "mysql",
        "8.4",
        3306,
        "MYSQL",
        Arc::new(MysqlDriver),
        ConnectConfig::Mysql,
    )
    .await;
}

#[tokio::test]
#[ignore = "starts a disposable Docker container"]
async fn mariadb() {
    verify(
        "mariadb",
        "11.4",
        3306,
        "MYSQL",
        Arc::new(MysqlDriver),
        ConnectConfig::Mysql,
    )
    .await;
}

#[tokio::test]
#[ignore = "starts a disposable Docker container and generates fixture certificates with OpenSSL"]
async fn postgres_tls_modes_and_mutual_tls() {
    use dbcore_conformance::run_ok;
    use dbcore_domain::{CellValue, ErrorCode};

    let certs = tempfile::tempdir().expect("certificate directory");
    make_certificates(certs.path());
    let init = br#"#!/bin/sh
set -eu
cp /tmp/quarry-ca.pem "$PGDATA/quarry-ca.pem"
cp /tmp/quarry-server.pem "$PGDATA/quarry-server.pem"
cp /tmp/quarry-server.key "$PGDATA/quarry-server.key"
chmod 600 "$PGDATA/quarry-server.key"
psql --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" --no-password \
  -c 'CREATE ROLE quarry_tls LOGIN'
cat >>"$PGDATA/postgresql.conf" <<'CONF'
ssl = on
ssl_ca_file = 'quarry-ca.pem'
ssl_cert_file = 'quarry-server.pem'
ssl_key_file = 'quarry-server.key'
CONF
{
  printf 'hostssl all quarry_tls all cert\nhostnossl all quarry_tls all reject\n'
  cat "$PGDATA/pg_hba.conf"
} >"$PGDATA/quarry-pg_hba.conf"
mv "$PGDATA/quarry-pg_hba.conf" "$PGDATA/pg_hba.conf"
"#;
    let container = GenericImage::new("postgres", "17-alpine")
        .with_exposed_port(5432.tcp())
        .with_env_var("POSTGRES_USER", USER)
        .with_env_var("POSTGRES_PASSWORD", PASSWORD)
        .with_env_var("POSTGRES_DB", DATABASE)
        .with_copy_to("/tmp/quarry-ca.pem", certs.path().join("ca.pem"))
        .with_copy_to("/tmp/quarry-server.pem", certs.path().join("server.pem"))
        .with_copy_to(
            CopyTargetOptions::new("/tmp/quarry-server.key").with_mode(0o644),
            certs.path().join("server.key"),
        )
        .with_copy_to(
            "/docker-entrypoint-initdb.d/00-quarry-tls.sh",
            init.to_vec(),
        )
        .start()
        .await
        .expect("start TLS fixture");
    let target = Target {
        driver: Arc::new(PostgresDriver::new()),
        config: ConnectConfig::Postgres(NetworkConfig {
            host: "localhost".into(),
            port: container
                .get_host_port_ipv4(5432.tcp())
                .await
                .expect("fixture port"),
            database: Some(DATABASE.into()),
            user: USER.into(),
            forward_address: None,
            read_only: false,
            tls: TlsConfig {
                mode: TlsMode::Disable,
                ..TlsConfig::default()
            },
        }),
        password: Some(PASSWORD.into()),
    };
    wait_for_fixture(&target).await;

    for mode in [
        TlsMode::Disable,
        TlsMode::Prefer,
        TlsMode::Require,
        TlsMode::VerifyCa,
        TlsMode::VerifyFull,
    ] {
        let config = target.with_network(|config| {
            config.tls.mode = mode;
            if matches!(mode, TlsMode::VerifyCa | TlsMode::VerifyFull) {
                config.tls.ca_file = Some(certs.path().join("ca.pem"));
            }
            if mode == TlsMode::VerifyCa {
                // The server cert has a DNS SAN for localhost only.
                config.host = "127.0.0.1".into();
            }
        });
        let mut conn = target
            .driver
            .connect(&config, target.credentials())
            .await
            .unwrap_or_else(|error| panic!("{mode:?} connection: {error}"));
        let status = run_ok(
            conn.as_mut(),
            "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
        )
        .await;
        assert_eq!(
            status.rows,
            [vec![CellValue::Bool(mode != TlsMode::Disable)]]
        );
    }

    let bad_name = target.with_network(|config| {
        config.host = "127.0.0.1".into();
        config.tls.mode = TlsMode::VerifyFull;
        config.tls.ca_file = Some(certs.path().join("ca.pem"));
    });
    let error = target
        .driver
        .connect(&bad_name, target.credentials())
        .await
        .expect_err("verify-full should reject an IP missing from the SAN");
    assert_eq!(error.code, ErrorCode::Tls);

    let no_client_cert = target.with_network(|config| {
        config.user = "quarry_tls".into();
        config.tls.mode = TlsMode::VerifyFull;
        config.tls.ca_file = Some(certs.path().join("ca.pem"));
    });
    let error = target
        .driver
        .connect(&no_client_cert, target.credentials())
        .await
        .expect_err("the server requires a client certificate");
    assert_eq!(error.code, ErrorCode::AuthFailed);
    let ConnectConfig::Postgres(mut config) = no_client_cert else {
        panic!("expected PostgreSQL config");
    };
    config.tls.client_cert_file = Some(certs.path().join("client.pem"));
    config.tls.client_key_file = Some(certs.path().join("client.key"));
    let mut conn = target
        .driver
        .connect(&ConnectConfig::Postgres(config), target.credentials())
        .await
        .expect("mutual TLS");
    let identity = run_ok(conn.as_mut(), "SELECT current_user::text").await;
    assert_eq!(identity.rows, [vec![CellValue::Text("quarry_tls".into())]]);
}

fn make_certificates(directory: &std::path::Path) {
    let openssl = |args: &[&str]| {
        let output = std::process::Command::new("openssl")
            .current_dir(directory)
            .args(args)
            .output()
            .expect("start OpenSSL");
        assert!(
            output.status.success(),
            "OpenSSL fixture generation: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    openssl(&[
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-days",
        "1",
        "-subj",
        "/CN=Quarry Conformance CA",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-keyout",
        "ca.key",
        "-out",
        "ca.pem",
    ]);
    for (name, subject, options) in [
        (
            "server",
            "/CN=localhost",
            "extendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost\n",
        ),
        ("client", "/CN=quarry_tls", "extendedKeyUsage=clientAuth\n"),
    ] {
        let request = format!("{name}.csr");
        let key = format!("{name}.key");
        let cert = format!("{name}.pem");
        std::fs::write(directory.join("extensions.conf"), options).expect("certificate extensions");
        openssl(&[
            "req",
            "-new",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-subj",
            subject,
            "-keyout",
            &key,
            "-out",
            &request,
        ]);
        openssl(&[
            "x509",
            "-req",
            "-in",
            &request,
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-days",
            "1",
            "-extfile",
            "extensions.conf",
            "-out",
            &cert,
        ]);
    }
}
