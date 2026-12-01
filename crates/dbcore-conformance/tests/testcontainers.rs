//! Opt-in standalone driver checks. Requires a local Docker daemon.

use std::{sync::Arc, time::Duration};

use dbcore_conformance::{Target, check_basics, check_connect_errors, check_sql_error};
use dbcore_domain::{ConnectConfig, Driver, IntrospectQuery, NetworkConfig, TlsConfig, TlsMode};
use dbcore_driver_mysql::MysqlDriver;
use dbcore_driver_postgres::PostgresDriver;
use testcontainers::{GenericImage, ImageExt, core::IntoContainerPort, runners::AsyncRunner};

const USER: &str = "quarry";
const PASSWORD: &str = "disposable";
const DATABASE: &str = "quarry";

async fn verify(
    image: &str,
    tag: &str,
    container_port: u16,
    env_prefix: &str,
    driver: Arc<dyn Driver>,
    wrap: fn(NetworkConfig) -> ConnectConfig,
) {
    let container = GenericImage::new(image, tag)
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
        .with_env_var("MYSQL_ROOT_PASSWORD", "disposable-root")
        .start()
        .await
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
            tls: TlsConfig {
                mode: TlsMode::Disable,
                ..TlsConfig::default()
            },
        }),
        password: Some(PASSWORD.into()),
    };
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
    check_basics(&target).await;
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
