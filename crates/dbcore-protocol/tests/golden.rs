//! Golden JSON fixtures pin the wire shapes. A failing test here means the
//! protocol changed: keep changes additive, then refresh the fixtures with
//! `UPDATE_FIXTURES=1 cargo test -p dbcore-protocol --test golden` and review
//! the diff. Fixtures named `*_phase0` are frozen to prove old payloads
//! still parse; never regenerate them.

use std::path::PathBuf;

use dbcore_protocol::{
    ApplyTableEditsParams, ApplyTableEditsResult, BinaryPreview, BrowseTableParams,
    BrowseTableResult, CancelJobParams, CancelParams, Capabilities, Cell, Column, ColumnValuePair,
    ConnectConfig, ConnectParams, ConnectResult, DdlColumnSpec, DdlOperation, DescribeTableParams,
    DescribeTableResult, DriverName, EditValue, ErrorCode, ErrorData, ExecuteParams, ExecuteResult,
    ExportFormat, ExportOptions, ExportParams, FetchCellParams, FetchCellResult, FetchRowsParams,
    FetchRowsResult, FilterOperator, FullCell, ImportColumnMapping, ImportDataParams, ImportFormat,
    ImportOptions, InitializeParams, InitializeResult, JobEvent, JobEventParams,
    LspServerCapabilities, NetworkConnectConfig, Notice, NoticeSeverity, PlanTableDdlParams,
    PlanTableDdlResult, PlanTableEditsParams, PlanTableEditsResult, PreviewImportParams,
    PreviewImportResult, QueryError, QueryEvent, QueryEventParams, ServerInfo, StartJobResult,
    StatementKind, TableColumnMeta, TableEdit, TableEditSummary, TableFilter, TableSort,
    TestConnectionParams, TestConnectionResult, TextRange, TlsMode, TlsSettings, TruncatedText,
};
use secrecy::ExposeSecret;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.json"))
}

fn read_fixture(name: &str) -> Value {
    let text = std::fs::read_to_string(fixture_path(name))
        .unwrap_or_else(|e| panic!("missing fixture {name}: {e}"));
    serde_json::from_str(&text).expect("fixture is valid JSON")
}

/// Serializes `value`, compares it to the fixture, and checks the fixture
/// still deserializes to the same value (backward compatibility).
fn assert_golden<T>(name: &str, value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let actual = serde_json::to_value(value).expect("serializable");
    if std::env::var_os("UPDATE_FIXTURES").is_some() {
        let mut text = serde_json::to_string_pretty(&actual).expect("serializable");
        text.push('\n');
        std::fs::write(fixture_path(name), text).expect("fixture written");
    }
    let expected = read_fixture(name);
    assert_eq!(actual, expected, "wire shape of {name} changed");
    let parsed: T = serde_json::from_value(expected).expect("fixture parses");
    assert_eq!(
        &parsed, value,
        "fixture {name} no longer parses to the same value"
    );
}

#[test]
fn initialize() {
    let params: InitializeParams = serde_json::from_value(read_fixture("initialize_params"))
        .expect("LSP initialize params parse, ignoring unknown fields");
    let options = params.initialization_options.unwrap();
    assert_eq!(options.protocol_version, 1);
    assert_eq!(options.global_storage_path.as_deref(), Some("/tmp/quarry"));

    assert_golden(
        "initialize_result",
        &InitializeResult {
            query_safety: None,
            ssh_tunnels: None,
            capabilities: LspServerCapabilities::default(),
            server_info: ServerInfo {
                name: "dbcored".into(),
                version: "0.1.0".into(),
            },
            protocol_version: 1,
            drivers: vec![DriverName::Sqlite],
        },
    );
}

#[test]
fn connect() {
    let params: ConnectParams = serde_json::from_value(read_fixture("connect_params")).unwrap();
    assert_eq!(params.profile_id, "p1");
    assert_eq!(
        params.secret.as_ref().map(|s| s.expose_secret().to_owned()),
        Some("sentinel-password".into())
    );
    assert!(
        !format!("{params:?}").contains("sentinel-password"),
        "Debug must redact the secret"
    );

    assert_golden(
        "connect_result",
        &ConnectResult {
            session_id: "s-1".into(),
            server_version: "SQLite 3.50.0".into(),
            capabilities: Capabilities {
                cancel: true,
                transactions: true,
                schemas: false,
                introspection: true,
                editable: false,
            },
        },
    );
}

#[test]
fn test_connection() {
    let params: TestConnectionParams =
        serde_json::from_value(read_fixture("test_connection_params")).unwrap();
    assert_eq!(
        params.secret.as_ref().map(|s| s.expose_secret().to_owned()),
        Some("sentinel-test-password".into())
    );
    assert!(
        !format!("{params:?}").contains("sentinel-test-password"),
        "Debug must redact testConnection secrets"
    );
    assert_golden(
        "test_connection_result",
        &TestConnectionResult {
            server_version: "PostgreSQL 17.2".into(),
            latency_ms: 18,
            tls_active: true,
        },
    );
}

#[test]
fn connect_to_network_databases() {
    let params: ConnectParams =
        serde_json::from_value(read_fixture("connect_params_postgres")).unwrap();
    assert_eq!(
        params.config,
        ConnectConfig::Postgres(NetworkConnectConfig {
            read_only: None,
            host: "db.example.com".into(),
            port: 5432,
            user: "app".into(),
            database: Some("app".into()),
            tls: Some(TlsSettings {
                mode: TlsMode::VerifyFull,
                ca_file: Some("/etc/ssl/corp-ca.pem".into()),
                client_cert_file: None,
                client_key_file: None,
            }),
        })
    );
    assert!(!format!("{params:?}").contains("sentinel-password"));
    // TLS settings are optional; MySQL shares the network shape.
    let minimal: ConnectConfig =
        serde_json::from_str(r#"{"driver":"mysql","host":"h","port":3306,"user":"u"}"#).unwrap();
    assert!(matches!(
        minimal,
        ConnectConfig::Mysql(NetworkConnectConfig { tls: None, .. })
    ));
}

#[test]
fn capabilities_from_older_cores_parse() {
    // Phase 0 cores did not send `editable`.
    let caps: Capabilities = serde_json::from_str(
        r#"{"cancel":true,"transactions":true,"schemas":false,"introspection":true}"#,
    )
    .unwrap();
    assert!(!caps.editable);
}

#[test]
fn execute_and_cancel() {
    assert_golden(
        "execute_params",
        &ExecuteParams {
            confirm_destructive: None,
            destructive_confirmed: None,
            session_id: "s-1".into(),
            sql: "SELECT 1;\nSELECT 2;".into(),
            cursor_offset: Some(12),
        },
    );
    let verbatim: ExecuteParams =
        serde_json::from_str(r#"{"sessionId":"s-1","sql":"SELECT 1"}"#).unwrap();
    assert_eq!(verbatim.cursor_offset, None);

    assert_golden(
        "execute_result",
        &ExecuteResult {
            query_id: "q-1".into(),
            statement_range: TextRange { start: 0, end: 18 },
            statements: vec![
                TextRange { start: 0, end: 8 },
                TextRange { start: 10, end: 18 },
            ],
        },
    );
    assert_golden(
        "cancel_params",
        &CancelParams {
            query_id: "q-1".into(),
        },
    );
}

#[test]
fn query_events() {
    let events = vec![
        QueryEventParams {
            query_id: "q-1".into(),
            event: QueryEvent::Started {},
        },
        QueryEventParams {
            query_id: "q-1".into(),
            event: QueryEvent::Columns {
                result_id: "r-1".into(),
                columns: vec![Column {
                    name: "id".into(),
                    type_name: Some("INTEGER".into()),
                    nullable: None,
                    is_primary_key: None,
                }],
                statement_index: 0,
            },
        },
        QueryEventParams {
            query_id: "q-1".into(),
            event: QueryEvent::Progress {
                result_id: "r-1".into(),
                row_count: 1024,
                elapsed_ms: 100,
                statement_index: 0,
            },
        },
        QueryEventParams {
            query_id: "q-1".into(),
            event: QueryEvent::Finished {
                result_id: Some("r-1".into()),
                row_count: 2000,
                rows_affected: None,
                elapsed_ms: 140,
                truncated: false,
            },
        },
        QueryEventParams {
            query_id: "q-2".into(),
            event: QueryEvent::Failed {
                error: QueryError {
                    code: ErrorCode::SqlError,
                    message: "near \"SELEC\": syntax error".into(),
                    sqlstate: None,
                    position: Some(1),
                },
                elapsed_ms: 2,
                statement_index: Some(1),
            },
        },
        QueryEventParams {
            query_id: "q-2".into(),
            event: QueryEvent::StatementStarted {
                statement_index: 1,
                statement_kind: StatementKind::Dml,
            },
        },
        QueryEventParams {
            query_id: "q-2".into(),
            event: QueryEvent::Notice {
                statement_index: 1,
                notice: Notice {
                    severity: NoticeSeverity::Warning,
                    message: "table \"t\" does not exist, skipping".into(),
                    sqlstate: Some("00000".into()),
                },
            },
        },
        QueryEventParams {
            query_id: "q-2".into(),
            event: QueryEvent::StatementDone {
                statement_index: 1,
                result_id: None,
                row_count: 0,
                rows_affected: Some(3),
                elapsed_ms: 4,
                truncated: false,
                error: None,
            },
        },
    ];
    assert_golden("query_events", &events);
}

#[test]
fn phase_zero_payloads_still_parse() {
    // Frozen copies of the Phase 0 fixtures; never regenerate these.
    let events: Vec<QueryEventParams> =
        serde_json::from_value(read_fixture("query_events_phase0")).unwrap();
    assert!(matches!(
        events[1].event,
        QueryEvent::Columns {
            statement_index: 0,
            ..
        }
    ));
    assert!(matches!(
        events[4].event,
        QueryEvent::Failed {
            statement_index: None,
            ..
        }
    ));
    let result: ExecuteResult =
        serde_json::from_value(read_fixture("execute_result_phase0")).unwrap();
    assert!(result.statements.is_empty());
}

#[test]
fn fetch_rows() {
    assert_golden(
        "fetch_rows_params",
        &FetchRowsParams {
            result_id: "r-1".into(),
            offset: 0,
            limit: 200,
            structured_previews: None,
        },
    );
    assert_golden(
        "fetch_rows_result",
        &FetchRowsResult {
            rows: vec![
                vec![
                    Cell::Int(1),
                    Cell::Text("9007199254740993".into()),
                    Cell::Float(2.5),
                    Cell::Null,
                ],
                vec![
                    Cell::Bool(true),
                    Cell::Text("12.3400".into()),
                    Cell::Binary(BinaryPreview {
                        len: 3,
                        preview_hex: "00ff10".into(),
                    }),
                    Cell::Text(String::new()),
                ],
                vec![
                    Cell::Truncated(TruncatedText {
                        len: 70_000,
                        preview: "lorem".into(),
                        truncated: true,
                    }),
                    Cell::Null,
                    Cell::Null,
                    Cell::Null,
                ],
            ],
            total_known: 3,
            complete: true,
            truncated: false,
        },
    );
}

#[test]
fn fetch_cell() {
    assert_golden(
        "fetch_cell_params",
        &FetchCellParams {
            result_id: "r-1".into(),
            row: 2,
            column: 0,
        },
    );
    assert_golden(
        "fetch_cell_result",
        &FetchCellResult {
            cell: FullCell {
                text: Some("lorem ipsum".into()),
                binary: false,
                len: 11,
                truncated: false,
            },
        },
    );
}

#[test]
fn error_data() {
    assert_golden(
        "error_data",
        &ErrorData {
            ssh_fingerprint: None,
            code: ErrorCode::InvalidParams,
            sqlstate: None,
            position: None,
        },
    );
}

#[test]
fn browse_table() {
    assert_golden(
        "browse_table_params",
        &BrowseTableParams {
            session_id: "s-1".into(),
            path: vec!["app".into(), "public".into(), "users".into()],
            filters: Some(vec![TableFilter {
                column: "active".into(),
                operator: FilterOperator::Eq,
                value: Some("true".into()),
            }]),
            raw_where: None,
            sort: Some(vec![TableSort {
                column: "id".into(),
                descending: true,
            }]),
            limit: Some(200),
            offset: Some(0),
        },
    );
    assert_golden(
        "browse_table_result",
        &BrowseTableResult {
            query_id: "q-9".into(),
            sql: "SELECT * FROM \"public\".\"users\" WHERE \"active\" = 'true' ORDER BY \"id\" DESC LIMIT 200".into(),
        },
    );
}

#[test]
fn table_edits() {
    let edits = vec![
        TableEdit::Update {
            primary_key: vec![ColumnValuePair {
                column: "id".into(),
                value: EditValue::Int {
                    value: "9007199254740993".into(),
                },
            }],
            changes: vec![
                ColumnValuePair {
                    column: "price".into(),
                    value: EditValue::Decimal {
                        value: "19.9900".into(),
                    },
                },
                ColumnValuePair {
                    column: "note".into(),
                    value: EditValue::Null,
                },
            ],
        },
        TableEdit::Delete {
            primary_key: vec![ColumnValuePair {
                column: "id".into(),
                value: EditValue::Int { value: "2".into() },
            }],
        },
    ];
    assert_golden(
        "plan_table_edits_params",
        &PlanTableEditsParams {
            session_id: "s-1".into(),
            path: vec!["main".into(), "items".into()],
            edits: edits.clone(),
        },
    );
    assert_golden(
        "plan_table_edits_result",
        &PlanTableEditsResult {
            statements: vec![
                "UPDATE \"main\".\"items\" SET \"price\" = 19.9900, \"note\" = NULL WHERE \"id\" = 9007199254740993;".into(),
                "DELETE FROM \"main\".\"items\" WHERE \"id\" = 2;".into(),
            ],
            destructive: true,
            summary: TableEditSummary {
                inserts: 0,
                updates: 1,
                deletes: 1,
            },
        },
    );
    assert_golden(
        "apply_table_edits_params",
        &ApplyTableEditsParams {
            session_id: "s-1".into(),
            path: vec!["main".into(), "items".into()],
            edits,
            confirm_destructive: Some(true),
            confirmed: Some(true),
        },
    );
    assert_golden(
        "apply_table_edits_result",
        &ApplyTableEditsResult {
            inserted: 0,
            updated: 1,
            deleted: 1,
            elapsed_ms: 5,
        },
    );
}

#[test]
fn describe_and_plan_ddl() {
    assert_golden(
        "describe_table_params",
        &DescribeTableParams {
            session_id: "s-1".into(),
            path: vec!["main".into(), "users".into()],
        },
    );
    assert_golden(
        "describe_table_result",
        &DescribeTableResult {
            schema: Some("main".into()),
            table: "users".into(),
            is_view: false,
            columns: vec![TableColumnMeta {
                name: "id".into(),
                data_type: "INTEGER".into(),
                nullable: false,
                default_value: None,
                is_primary_key: true,
                is_auto_increment: true,
                comment: None,
            }],
            primary_key: vec!["id".into()],
            indexes: vec![],
            foreign_keys: vec![],
            constraints: vec![],
            comment: None,
            ddl: "CREATE TABLE \"users\" (\"id\" INTEGER PRIMARY KEY AUTOINCREMENT);".into(),
        },
    );
    assert_golden(
        "plan_table_ddl_params",
        &PlanTableDdlParams {
            session_id: "s-1".into(),
            operation: DdlOperation::CreateTable {
                schema: None,
                name: "users".into(),
                columns: vec![DdlColumnSpec {
                    name: "id".into(),
                    data_type: "INTEGER".into(),
                    nullable: false,
                    default_value: None,
                    primary_key: true,
                    auto_increment: true,
                }],
                primary_key: vec!["id".into()],
                indexes: vec![],
                foreign_keys: vec![],
            },
        },
    );
    assert_golden(
        "plan_table_ddl_result",
        &PlanTableDdlResult {
            statements: vec![
                "CREATE TABLE \"users\" (\n    \"id\" INTEGER PRIMARY KEY AUTOINCREMENT\n);".into(),
            ],
            destructive: false,
            warnings: vec![],
        },
    );
}

#[test]
fn export_import_and_jobs() {
    assert_golden(
        "export_params_with_options",
        &ExportParams {
            result_id: "r-1".into(),
            format: ExportFormat::Csv,
            target_path: "/tmp/out.csv".into(),
            options: Some(ExportOptions {
                csv_delimiter: Some(";".into()),
                csv_include_header: Some(true),
                csv_quote_all: Some(false),
                json_ndjson: None,
                sql_table_name: None,
                sql_batch_size: None,
            }),
        },
    );
    assert_golden(
        "preview_import_params",
        &PreviewImportParams {
            source_path: "/tmp/in.csv".into(),
            format: ImportFormat::Csv,
            delimiter: Some(",".into()),
            has_header: Some(true),
            max_rows: Some(20),
        },
    );
    assert_golden(
        "preview_import_result",
        &PreviewImportResult {
            headers: vec!["id".into(), "name".into()],
            rows: vec![vec![Some("1".into()), Some("Ada".into())]],
        },
    );
    assert_golden(
        "import_data_params",
        &ImportDataParams {
            session_id: "s-1".into(),
            profile_id: "p-1".into(),
            path: vec!["main".into(), "users".into()],
            format: ImportFormat::Csv,
            source_path: "/tmp/in.csv".into(),
            mapping: vec![ImportColumnMapping {
                source_column: "name".into(),
                target_column: "name".into(),
            }],
            options: Some(ImportOptions {
                delimiter: Some(",".into()),
                has_header: Some(true),
                batch_size: Some(500),
            }),
        },
    );
    assert_golden(
        "start_job_result",
        &StartJobResult {
            job_id: "j-1".into(),
        },
    );
    assert_golden(
        "cancel_job_params",
        &CancelJobParams {
            job_id: "j-1".into(),
        },
    );
    assert_golden(
        "job_event_progress",
        &JobEventParams {
            job_id: "j-1".into(),
            event: JobEvent::Progress {
                completed: 256,
                total: Some(1024),
                unit: "pages".into(),
                message: Some("Copied 256 of 1024 pages…".into()),
            },
        },
    );
    assert_golden(
        "job_event_finished",
        &JobEventParams {
            job_id: "j-1".into(),
            event: JobEvent::Finished {
                rows_processed: Some(1200),
                bytes_written: None,
                target_path: None,
                message: Some("Imported 1200 rows".into()),
            },
        },
    );
}
