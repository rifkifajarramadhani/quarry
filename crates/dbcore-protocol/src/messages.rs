//! Request, response, and notification payloads for the `db/*` methods.

use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::cell::{Cell, FullCell};
use crate::error::QueryError;

// ---------------------------------------------------------------------------
// initialize
// ---------------------------------------------------------------------------

/// Sent by the extension as LSP `initializationOptions`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct InitializationOptions {
    pub protocol_version: u32,
    /// Where the core keeps temporary files: result spill goes under
    /// `<globalStoragePath>/spill`.
    #[serde(default)]
    #[ts(optional)]
    pub global_storage_path: Option<String>,
    /// Rows stored per result before it is truncated. Default 1,000,000.
    #[serde(default)]
    #[ts(optional)]
    pub max_rows: Option<u64>,
    /// Memory budget for stored rows across all results, in MiB, before
    /// they spill to disk. Default 256.
    #[serde(default)]
    #[ts(optional)]
    pub max_memory_mb: Option<u32>,
}

/// The subset of LSP `InitializeParams` the core reads. Unknown fields are
/// ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    #[serde(default)]
    pub initialization_options: Option<InitializationOptions>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    /// Standard LSP capabilities.
    pub capabilities: LspServerCapabilities,
    pub server_info: ServerInfo,
    pub protocol_version: u32,
    pub drivers: Vec<DriverName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub query_safety: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub ssh_tunnels: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct LspServerCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub text_document_sync: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub hover_provider: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub completion_provider: Option<CompletionOptions>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CompletionOptions {
    pub trigger_characters: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum DriverName {
    Sqlite,
    Postgres,
    Mysql,
}

// ---------------------------------------------------------------------------
// db/connect, db/disconnect
// ---------------------------------------------------------------------------

/// `db/connect` params. `secret` is deserialized straight into a
/// `SecretString`, so it is never held as a plain `String` and `Debug`
/// redacts it.
#[derive(Debug, Clone, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ConnectParams {
    pub profile_id: String,
    pub config: ConnectConfig,
    #[serde(default)]
    #[ts(optional, type = "string")]
    pub secret: Option<SecretString>,
    #[serde(default)]
    #[ts(optional)]
    pub ssh: Option<SshSettings>,
    #[serde(default)]
    #[ts(optional, type = "string")]
    pub ssh_secret: Option<SecretString>,
    #[serde(default)]
    #[ts(optional)]
    pub approved_ssh_fingerprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SshSettings {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub authentication: SshAuthentication,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub private_key_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum SshAuthentication {
    Password,
    PrivateKey,
    Agent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "driver", rename_all = "lowercase")]
pub enum ConnectConfig {
    Sqlite(SqliteConnectConfig),
    Postgres(NetworkConnectConfig),
    /// MySQL and MariaDB.
    Mysql(NetworkConnectConfig),
}

/// A server reached over TCP (or, for PostgreSQL, a Unix socket directory
/// given as an absolute `host` path).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct NetworkConnectConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    #[serde(default)]
    #[ts(optional)]
    pub database: Option<String>,
    /// Defaults to `verify-full` when absent.
    #[serde(default)]
    #[ts(optional)]
    pub tls: Option<TlsSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub read_only: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TlsSettings {
    pub mode: TlsMode,
    /// PEM file of trusted CAs; replaces the operating system's trust store.
    #[serde(default)]
    #[ts(optional)]
    pub ca_file: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub client_cert_file: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub client_key_file: Option<String>,
}

/// libpq-style TLS modes. Only `verify-ca` and `verify-full` authenticate
/// the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "kebab-case")]
pub enum TlsMode {
    Disable,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SqliteConnectConfig {
    pub path: String,
    #[serde(default)]
    #[ts(optional)]
    pub create_if_missing: Option<bool>,
    #[serde(default)]
    #[ts(optional)]
    pub read_only: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ConnectResult {
    pub session_id: String,
    pub server_version: String,
    pub capabilities: Capabilities,
}

/// `db/testConnection` params. Secrets travel as `SecretString` so `Debug`
/// redacts them.
#[derive(Debug, Clone, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TestConnectionParams {
    pub config: ConnectConfig,
    #[serde(default)]
    #[ts(optional, type = "string")]
    pub secret: Option<SecretString>,
    #[serde(default)]
    #[ts(optional)]
    pub ssh: Option<SshSettings>,
    #[serde(default)]
    #[ts(optional, type = "string")]
    pub ssh_secret: Option<SecretString>,
    #[serde(default)]
    #[ts(optional)]
    pub approved_ssh_fingerprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TestConnectionResult {
    pub server_version: String,
    pub latency_ms: u64,
    pub tls_active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[allow(clippy::struct_excessive_bools)] // Independent feature flags.
pub struct Capabilities {
    pub cancel: bool,
    pub transactions: bool,
    pub schemas: bool,
    pub introspection: bool,
    /// Reserved for grid data editing. Absent from older cores; always
    /// `false` today.
    #[serde(default)]
    pub editable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DisconnectParams {
    pub session_id: String,
}

/// An empty `{}` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct EmptyResult {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionLostParams {
    pub session_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum TransactionAction {
    Begin,
    Commit,
    Rollback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TransactionParams {
    pub session_id: String,
    pub action: TransactionAction,
}

// ---------------------------------------------------------------------------
// db/execute, db/cancel
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteParams {
    pub session_id: String,
    /// The text to run from: the whole document, or the user's selection.
    pub sql: String,
    /// When present, run the statement under this cursor offset in `sql`,
    /// counted in UTF-16 code units as VS Code reports it. When absent, run
    /// every statement in `sql` in order, each exactly as written; the
    /// script stops at the first failing statement.
    #[serde(default)]
    #[ts(optional)]
    pub cursor_offset: Option<u32>,
    /// Apply the extension's effective confirmation policy to this execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub confirm_destructive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub destructive_confirmed: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteResult {
    pub query_id: String,
    /// From the first statement's start to the last one's end, as UTF-16
    /// offsets into the submitted `sql`.
    pub statement_range: TextRange,
    /// Each statement that runs, in order. Events refer to them by index.
    #[serde(default)]
    pub statements: Vec<TextRange>,
}

/// A half-open range of UTF-16 code-unit offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct TextRange {
    pub start: u32,
    pub end: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CancelParams {
    pub query_id: String,
}

// ---------------------------------------------------------------------------
// db/queryEvent (notification, core -> extension)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct QueryEventParams {
    pub query_id: String,
    #[serde(flatten)]
    pub event: QueryEvent,
}

/// Query lifecycle events. A query runs one or more statements in order;
/// `statementIndex` refers to [`ExecuteResult::statements`]. Cores before
/// multi-statement support omit it, which reads as statement 0.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum QueryEvent {
    Started {},
    StatementStarted {
        statement_index: u32,
        /// Best-effort classification; `unknown` when the SQL did not parse.
        statement_kind: StatementKind,
    },
    Columns {
        result_id: String,
        columns: Vec<Column>,
        #[serde(default)]
        statement_index: u32,
    },
    /// Sent at most every 100 ms while rows arrive.
    Progress {
        result_id: String,
        row_count: u64,
        elapsed_ms: u64,
        #[serde(default)]
        statement_index: u32,
    },
    /// A server notice or warning raised by a statement.
    Notice {
        statement_index: u32,
        notice: Notice,
    },
    /// One statement ended. When `error` is set, the script stopped there
    /// and a `failed` event follows.
    StatementDone {
        statement_index: u32,
        /// Present when the statement returned rows.
        result_id: Option<String>,
        row_count: u64,
        rows_affected: Option<u64>,
        elapsed_ms: u64,
        truncated: bool,
        error: Option<QueryError>,
    },
    /// Every statement ran. Summarizes the query: the last result, the
    /// total affected rows, and whether any result was truncated.
    Finished {
        /// Present when the last row-returning statement returned rows.
        result_id: Option<String>,
        row_count: u64,
        rows_affected: Option<u64>,
        elapsed_ms: u64,
        /// The row cap stopped a read early.
        truncated: bool,
    },
    Failed {
        error: QueryError,
        elapsed_ms: u64,
        /// The statement that failed, when one had started.
        #[serde(default)]
        statement_index: Option<u32>,
    },
}

/// What kind of statement ran, for labels in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum StatementKind {
    Select,
    Dml,
    Ddl,
    Tx,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    pub severity: NoticeSeverity,
    pub message: String,
    pub sqlstate: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum NoticeSeverity {
    Info,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct Column {
    pub name: String,
    pub type_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub nullable: Option<bool>,
    /// Reserved for grid editing and schema hints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub is_primary_key: Option<bool>,
}

// ---------------------------------------------------------------------------
// db/fetchRows, db/disposeResult
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct FetchRowsParams {
    pub result_id: String,
    pub offset: u64,
    /// At most [`crate::MAX_PAGE_LIMIT`].
    pub limit: u32,
    /// Enables the structured preview for long text. Older clients receive a string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub structured_previews: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct FetchRowsResult {
    /// Rows as positional arrays, aligned with the result's columns.
    pub rows: Vec<Vec<Cell>>,
    /// Rows stored so far.
    pub total_known: u64,
    /// No more rows will arrive.
    pub complete: bool,
    pub truncated: bool,
}

/// `db/fetchCell` params: one cell of a stored result, by position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct FetchCellParams {
    pub result_id: String,
    pub row: u64,
    pub column: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct FetchCellResult {
    pub cell: FullCell,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DisposeResultParams {
    pub result_id: String,
}

/// Loads the children at a path using the session's metadata connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct IntrospectParams {
    pub session_id: String,
    pub path: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum SchemaNodeKind {
    Database,
    Schema,
    Table,
    View,
    Column,
    Index,
    ForeignKey,
    Trigger,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SchemaNode {
    pub kind: SchemaNodeKind,
    pub name: String,
    pub detail: Option<String>,
    pub has_children: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    Csv,
    Json,
    Sql,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ExportOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub csv_delimiter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub csv_include_header: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub csv_quote_all: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub json_ndjson: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub sql_table_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub sql_batch_size: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ExportParams {
    pub result_id: String,
    pub format: ExportFormat,
    pub target_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub options: Option<ExportOptions>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub rows_written: u64,
}

/// Splits editor text without creating a database session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SplitParams {
    pub driver: DriverName,
    pub sql: String,
}

// ---------------------------------------------------------------------------
// db/browseTable (Phase 3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum FilterOperator {
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
    Like,
    Ilike,
    IsNull,
    IsNotNull,
    In,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TableFilter {
    pub column: String,
    pub operator: FilterOperator,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TableSort {
    pub column: String,
    #[serde(default)]
    pub descending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BrowseTableParams {
    pub session_id: String,
    pub path: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub filters: Option<Vec<TableFilter>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub raw_where: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub sort: Option<Vec<TableSort>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub offset: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BrowseTableResult {
    pub query_id: String,
    pub sql: String,
}

// ---------------------------------------------------------------------------
// db/planTableEdits, db/applyTableEdits (Phase 3)
// ---------------------------------------------------------------------------

/// Typed edit value sent from the grid, preserving exact decimals, 64-bit
/// integers outside JS safe range, `NULL` vs `""`, booleans, JSON, and bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum EditValue {
    Null,
    Bool {
        value: bool,
    },
    /// Exact 64-bit integer encoded as decimal string to avoid JS precision loss.
    Int {
        value: String,
    },
    Float {
        value: f64,
    },
    Decimal {
        value: String,
    },
    Text {
        value: String,
    },
    Json {
        value: String,
    },
    BytesHex {
        value: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ColumnValuePair {
    pub column: String,
    pub value: EditValue,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TableEdit {
    Insert {
        values: Vec<ColumnValuePair>,
    },
    Update {
        primary_key: Vec<ColumnValuePair>,
        changes: Vec<ColumnValuePair>,
    },
    Delete {
        primary_key: Vec<ColumnValuePair>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TableEditSummary {
    pub inserts: u64,
    pub updates: u64,
    pub deletes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PlanTableEditsParams {
    pub session_id: String,
    pub path: Vec<String>,
    pub edits: Vec<TableEdit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PlanTableEditsResult {
    pub statements: Vec<String>,
    pub destructive: bool,
    pub summary: TableEditSummary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ApplyTableEditsParams {
    pub session_id: String,
    pub path: Vec<String>,
    pub edits: Vec<TableEdit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub confirm_destructive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub confirmed: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ApplyTableEditsResult {
    pub inserted: u64,
    pub updated: u64,
    pub deleted: u64,
    pub elapsed_ms: u64,
}

// ---------------------------------------------------------------------------
// db/describeTable, db/planTableDdl (Phase 3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DescribeTableParams {
    pub session_id: String,
    pub path: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TableColumnMeta {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default_value: Option<String>,
    pub is_primary_key: bool,
    pub is_auto_increment: bool,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TableIndexMeta {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TableForeignKeyMeta {
    pub name: String,
    pub columns: Vec<String>,
    pub referenced_table: String,
    pub referenced_columns: Vec<String>,
    pub on_update: Option<String>,
    pub on_delete: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TableConstraintMeta {
    pub name: String,
    pub kind: String,
    pub definition: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DescribeTableResult {
    pub schema: Option<String>,
    pub table: String,
    pub is_view: bool,
    pub columns: Vec<TableColumnMeta>,
    pub primary_key: Vec<String>,
    pub indexes: Vec<TableIndexMeta>,
    pub foreign_keys: Vec<TableForeignKeyMeta>,
    pub constraints: Vec<TableConstraintMeta>,
    pub comment: Option<String>,
    pub ddl: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DdlColumnSpec {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub default_value: Option<String>,
    #[serde(default)]
    pub primary_key: bool,
    #[serde(default)]
    pub auto_increment: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DdlIndexSpec {
    pub name: String,
    pub columns: Vec<String>,
    #[serde(default)]
    pub unique: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DdlForeignKeySpec {
    pub name: String,
    pub columns: Vec<String>,
    pub referenced_table: String,
    pub referenced_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub on_update: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub on_delete: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum AlterTableOp {
    AddColumn {
        column: DdlColumnSpec,
    },
    DropColumn {
        name: String,
    },
    RenameColumn {
        from: String,
        to: String,
    },
    AlterColumn {
        name: String,
        data_type: String,
        nullable: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        default_value: Option<String>,
    },
    AddIndex {
        index: DdlIndexSpec,
    },
    DropIndex {
        name: String,
    },
    AddForeignKey {
        foreign_key: DdlForeignKeySpec,
    },
    DropForeignKey {
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum DdlOperation {
    CreateTable {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        schema: Option<String>,
        name: String,
        columns: Vec<DdlColumnSpec>,
        #[serde(default)]
        primary_key: Vec<String>,
        #[serde(default)]
        indexes: Vec<DdlIndexSpec>,
        #[serde(default)]
        foreign_keys: Vec<DdlForeignKeySpec>,
    },
    AlterTable {
        path: Vec<String>,
        changes: Vec<AlterTableOp>,
    },
    RenameTable {
        path: Vec<String>,
        new_name: String,
    },
    TruncateTable {
        path: Vec<String>,
    },
    DropTable {
        path: Vec<String>,
        #[serde(default)]
        if_exists: bool,
    },
    DropView {
        path: Vec<String>,
        #[serde(default)]
        if_exists: bool,
    },
    CreateDatabase {
        name: String,
    },
    DropDatabase {
        name: String,
        #[serde(default)]
        if_exists: bool,
    },
    CreateSchema {
        name: String,
    },
    DropSchema {
        name: String,
        #[serde(default)]
        if_exists: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PlanTableDdlParams {
    pub session_id: String,
    pub operation: DdlOperation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PlanTableDdlResult {
    pub statements: Vec<String>,
    pub destructive: bool,
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// Async jobs: db/previewImport, db/importData, db/startBackup, db/startRestore,
// db/cancelJob, db/jobEvent (Phase 3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum ImportFormat {
    Csv,
    Json,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PreviewImportParams {
    pub source_path: String,
    pub format: ImportFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub delimiter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub has_header: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub max_rows: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PreviewImportResult {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ImportColumnMapping {
    pub source_column: String,
    pub target_column: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ImportOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub delimiter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub has_header: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub batch_size: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ImportDataParams {
    pub session_id: String,
    pub profile_id: String,
    pub path: Vec<String>,
    pub format: ImportFormat,
    pub source_path: String,
    pub mapping: Vec<ImportColumnMapping>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub options: Option<ImportOptions>,
}

#[derive(Debug, Clone, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct StartBackupParams {
    pub profile_id: String,
    pub config: ConnectConfig,
    #[serde(default)]
    #[ts(optional, type = "string")]
    pub secret: Option<SecretString>,
    #[serde(default)]
    #[ts(optional)]
    pub ssh: Option<SshSettings>,
    #[serde(default)]
    #[ts(optional, type = "string")]
    pub ssh_secret: Option<SecretString>,
    #[serde(default)]
    #[ts(optional)]
    pub approved_ssh_fingerprint: Option<String>,
    pub target_path: String,
}

#[derive(Debug, Clone, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct StartRestoreParams {
    pub profile_id: String,
    pub config: ConnectConfig,
    #[serde(default)]
    #[ts(optional, type = "string")]
    pub secret: Option<SecretString>,
    #[serde(default)]
    #[ts(optional)]
    pub ssh: Option<SshSettings>,
    #[serde(default)]
    #[ts(optional, type = "string")]
    pub ssh_secret: Option<SecretString>,
    #[serde(default)]
    #[ts(optional)]
    pub approved_ssh_fingerprint: Option<String>,
    pub source_path: String,
    #[serde(default)]
    pub confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct StartJobResult {
    pub job_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CancelJobParams {
    pub job_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum JobKind {
    Import,
    Backup,
    Restore,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct JobEventParams {
    pub job_id: String,
    #[serde(flatten)]
    pub event: JobEvent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum JobEvent {
    Started {
        job_kind: JobKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        message: Option<String>,
    },
    Progress {
        completed: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        total: Option<u64>,
        unit: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        message: Option<String>,
    },
    Finished {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        rows_processed: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        bytes_written: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        target_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        message: Option<String>,
    },
    Failed {
        error: QueryError,
    },
    Cancelled {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        message: Option<String>,
    },
}
