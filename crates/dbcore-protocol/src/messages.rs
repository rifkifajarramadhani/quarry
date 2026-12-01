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
    /// LSP server capabilities. Empty in Phase 0: the core offers no
    /// language features yet.
    pub capabilities: LspServerCapabilities,
    pub server_info: ServerInfo,
    pub protocol_version: u32,
    pub drivers: Vec<DriverName>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LspServerCapabilities {}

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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "driver", rename_all = "lowercase")]
pub enum ConnectConfig {
    Sqlite(SqliteConnectConfig),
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
    /// `sql` verbatim; it must contain exactly one statement.
    #[serde(default)]
    #[ts(optional)]
    pub cursor_offset: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteResult {
    pub query_id: String,
    /// The statement that runs, as UTF-16 offsets into the submitted `sql`.
    pub statement_range: TextRange,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum QueryEvent {
    Started {},
    Columns {
        result_id: String,
        columns: Vec<Column>,
    },
    /// Sent at most every 100 ms while rows arrive.
    Progress {
        result_id: String,
        row_count: u64,
        elapsed_ms: u64,
    },
    Finished {
        /// Present when the statement returned rows.
        result_id: Option<String>,
        row_count: u64,
        rows_affected: Option<u64>,
        elapsed_ms: u64,
        /// The row cap stopped the read early.
        truncated: bool,
    },
    Failed {
        error: QueryError,
        elapsed_ms: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct Column {
    pub name: String,
    pub type_name: Option<String>,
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
