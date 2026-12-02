#![allow(clippy::unwrap_used)] // Test assertions fail with the underlying diagnostic.

use std::time::Duration;

use async_trait::async_trait;
use dbcore_domain::{
    CellValue, ColumnMeta, ConnectConfig, Credentials, DatabaseDriver, ErrorCode, IntrospectQuery,
    NetworkConfig, ResultRow, RowSink, SinkError, Statement, TlsConfig, TlsMode,
};
use dbcore_driver_mysql::MysqlDriver;
use mysql_async::{Conn, OptsBuilder, prelude::Queryable};

#[derive(Default)]
struct Rows(Vec<ResultRow>);

#[async_trait]
impl RowSink for Rows {
    async fn columns(&mut self, _: Vec<ColumnMeta>) -> Result<(), SinkError> {
        Ok(())
    }

    async fn row(&mut self, row: ResultRow) -> Result<(), SinkError> {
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
        forward_address: None,
        read_only: false,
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
    conn.execute_query(
        &Statement::new("SELECT CAST('18446744073709551615' AS UNSIGNED), CAST(1.2300 AS DECIMAL(8,4)), X'00FF'"),
        &mut sink,
    ).await.unwrap();
    assert_eq!(
        sink.0,
        vec![vec![
            CellValue::Decimal("18446744073709551615".into()),
            CellValue::Decimal("1.2300".into()),
            CellValue::Bytes(vec![0, 255]),
        ]]
    );
    let databases = conn.introspect(IntrospectQuery::default()).await.unwrap();
    assert!(databases.iter().any(|node| node.name == database));

    sink.0.clear();
    conn.execute_query(&Statement::new("SELECT CONNECTION_ID()"), &mut sink)
        .await
        .unwrap();
    let CellValue::Int(connection_id) = sink.0[0][0] else {
        panic!("expected a numeric connection ID");
    };
    let ConnectConfig::Mysql(network) = &config else {
        unreachable!()
    };
    let mut observer = Conn::new(
        OptsBuilder::default()
            .ip_or_hostname(network.host.clone())
            .tcp_port(network.port)
            .user(Some(network.user.clone()))
            .pass(Some(std::env::var("QUARRY_MYSQL_PASSWORD").unwrap()))
            .prefer_socket(false),
    )
    .await
    .unwrap();
    let processlist = "SELECT COMMAND FROM information_schema.PROCESSLIST WHERE ID = ?";
    let cancel = conn.cancel_handle();
    let statement = Statement::new("SELECT SLEEP(60)");
    let execution = conn.execute_query(&statement, &mut sink);
    let request = async {
        loop {
            let command: Option<String> = observer
                .exec_first(processlist, (connection_id,))
                .await
                .unwrap();
            if command.as_deref() == Some("Execute") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel().await.unwrap();
        loop {
            let command: Option<String> = observer
                .exec_first(processlist, (connection_id,))
                .await
                .unwrap();
            if command.as_deref() != Some("Execute") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(execution, request)
    })
    .await
    .unwrap();
    // Both servers may return 1 from SLEEP instead of an interruption error.
    match result {
        Ok(_) => assert_eq!(sink.0.last(), Some(&vec![CellValue::Int(1)])),
        Err(error) => assert_eq!(error.code, ErrorCode::Cancelled),
    }
    cancel.cancel().await.unwrap();
    conn.ping().await.unwrap();

    let cancel = conn.cancel_handle();
    cancel.cancel().await.unwrap();
    let error = conn.execute_query(&statement, &mut sink).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Cancelled);
    conn.ping().await.unwrap();
}
