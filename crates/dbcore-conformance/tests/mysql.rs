//! MySQL and MariaDB conformance. Set QUARRY_TEST_MYSQL_URL for a live server.

use std::sync::Arc;

use dbcore_conformance::{
    Target, check_basics, check_connect_errors, check_sql_error, network_target,
};
use dbcore_domain::ConnectConfig;
use dbcore_driver_mysql::MysqlDriver;

fn target() -> Option<Target> {
    network_target(
        "QUARRY_TEST_MYSQL_URL",
        Arc::new(MysqlDriver),
        ConnectConfig::Mysql,
    )
}

#[tokio::test]
async fn shared_driver_contract() {
    let Some(target) = target() else { return };
    check_basics(&target).await;
    dbcore_conformance::check_network_read_only(&target).await;
    check_sql_error(&target, true).await;
    check_connect_errors(&target).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn row_cap_bounds_memory_on_five_million_rows() {
    let Some(target) = target() else { return };
    // A Cartesian product works on both MySQL and MariaDB without a
    // recursive CTE depth override or a persistent fixture table.
    let sql = "WITH digits AS (SELECT 0 AS n UNION ALL SELECT 1 UNION ALL SELECT 2                UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL                SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9)                SELECT a.n + 10*b.n + 100*c.n + 1000*d.n + 10000*e.n + 100000*f.n                FROM digits a CROSS JOIN digits b CROSS JOIN digits c                CROSS JOIN digits d CROSS JOIN digits e CROSS JOIN digits f                CROSS JOIN digits g WHERE g.n < 5";
    let report = engine::capped_scan(&target, sql).await;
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
