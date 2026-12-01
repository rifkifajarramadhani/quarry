#![allow(clippy::unwrap_used)] // Test assertions fail with the underlying diagnostic.

use std::time::Duration;

use async_trait::async_trait;
use dbcore_domain::{
    ColumnMeta, ConnectConfig, Credentials, Driver, ErrorCode, IntrospectQuery, NetworkConfig, Row,
    RowSink, SinkError, Statement, TlsConfig, TlsMode, Value,
};
use dbcore_driver_mysql::MysqlDriver;

#[derive(Default)]
struct Rows(Vec<Row>);

#[async_trait]
impl RowSink for Rows {
    async fn columns(&mut self, _: Vec<ColumnMeta>) -> Result<(), SinkError> {
        Ok(())
    }

    async fn row(&mut self, row: Row) -> Result<(), SinkError> {
        self.0.push(row);
        Ok(())
    }
}

#[tokio::test]
#[ignore = "requires a disposable MySQL or MariaDB server"]
async fn streams_exact_values_and_cancels_without_losing_session() {
    let database = std::env::var("QUARRY_MYSQL_DATABASE").unwrap();
    let config = ConnectConfig::Mysql(NetworkConfig {
        host: "127.0.0.1".into(),
        port: std::env::var("QUARRY_MYSQL_PORT").unwrap().parse().unwrap(),
        user: std::env::var("QUARRY_MYSQL_USER").unwrap(),
        database: Some(database.clone()),
        tls: TlsConfig {
            mode: TlsMode::Prefer,
            ..TlsConfig::default()
        },
    });
    let mut conn = MysqlDriver
        .connect(
            &config,
            Credentials::with_password(std::env::var("QUARRY_MYSQL_PASSWORD").unwrap().into()),
        )
        .await
        .unwrap();
    let mut sink = Rows::default();
    conn.execute(
        &Statement::new("SELECT CAST('18446744073709551615' AS UNSIGNED), CAST(1.2300 AS DECIMAL(8,4)), X'00FF'"),
        &mut sink,
    ).await.unwrap();
    assert_eq!(
        sink.0,
        vec![vec![
            Value::Decimal("18446744073709551615".into()),
            Value::Decimal("1.2300".into()),
            Value::Bytes(vec![0, 255]),
        ]]
    );
    let databases = conn.introspect(IntrospectQuery::default()).await.unwrap();
    assert!(databases.iter().any(|node| node.name == database));

    let cancel = conn.cancel_handle();
    let statement = Statement::new("SELECT SLEEP(60)");
    let execution = conn.execute(&statement, &mut sink);
    let request = async {
        tokio::time::sleep(Duration::from_millis(250)).await;
        cancel.cancel().await.unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(execution, request)
    })
    .await
    .unwrap();
    // Both servers may return 1 from SLEEP instead of an interruption error.
    match result {
        Ok(_) => assert_eq!(sink.0.last(), Some(&vec![Value::Int(1)])),
        Err(error) => assert_eq!(error.code, ErrorCode::Cancelled),
    }
    cancel.cancel().await.unwrap();
    conn.ping().await.unwrap();
}
