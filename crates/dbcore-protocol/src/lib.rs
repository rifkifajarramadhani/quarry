//! Wire DTOs shared with the VS Code extension.
//!
//! These types are the single source of truth for the protocol. The
//! TypeScript definitions in `extension/src/protocol/generated/` are generated
//! from them by the `gen-ts` binary; CI fails when the tracked files drift.

mod cell;
pub mod editor;
mod error;
mod messages;
pub mod typegen;

pub use cell::{
    BINARY_PREVIEW_BYTES, BinaryPreview, Cell, FullCell, MAX_CELL_BYTES, MAX_INSPECT_BINARY_BYTES,
    MAX_INSPECT_TEXT_BYTES, MAX_SAFE_INTEGER, TruncatedText,
};
pub use error::{ErrorCode, ErrorData, QueryError};
pub use messages::*;

/// Integer protocol version, checked during `initialize`. Bump it only for a
/// breaking change; additive changes keep the version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Largest `limit` accepted by `db/fetchRows`.
pub const MAX_PAGE_LIMIT: u32 = 2000;

/// JSON-RPC method names.
pub mod methods {
    pub const INITIALIZE: &str = "initialize";
    pub const INITIALIZED: &str = "initialized";
    pub const SHUTDOWN: &str = "shutdown";
    pub const EXIT: &str = "exit";
    pub const CANCEL_REQUEST: &str = "$/cancelRequest";

    pub const CONNECT: &str = "db/connect";
    pub const TEST_CONNECTION: &str = "db/testConnection";
    pub const DISCONNECT: &str = "db/disconnect";
    pub const INTROSPECT: &str = "db/introspect";
    pub const DESCRIBE_TABLE: &str = "db/describeTable";
    pub const PLAN_TABLE_DDL: &str = "db/planTableDdl";
    pub const TRANSACTION: &str = "db/transaction";
    pub const SESSION_LOST: &str = "db/sessionLost";
    pub const BIND_DOCUMENT: &str = "db/bindDocument";
    pub const REFRESH_SCHEMA: &str = "db/refreshSchema";
    pub const COMPLETION: &str = "textDocument/completion";
    pub const HOVER: &str = "textDocument/hover";
    pub const DID_OPEN: &str = "textDocument/didOpen";
    pub const DID_CHANGE: &str = "textDocument/didChange";
    pub const DID_CLOSE: &str = "textDocument/didClose";
    pub const DIAGNOSTICS: &str = "textDocument/publishDiagnostics";
    pub const EXECUTE: &str = "db/execute";
    pub const BROWSE_TABLE: &str = "db/browseTable";
    pub const PLAN_TABLE_EDITS: &str = "db/planTableEdits";
    pub const APPLY_TABLE_EDITS: &str = "db/applyTableEdits";
    pub const SPLIT: &str = "db/split";
    pub const QUERY_EVENT: &str = "db/queryEvent";
    pub const FETCH_ROWS: &str = "db/fetchRows";
    pub const FETCH_CELL: &str = "db/fetchCell";
    pub const EXPORT: &str = "db/export";
    pub const PREVIEW_IMPORT: &str = "db/previewImport";
    pub const IMPORT_DATA: &str = "db/importData";
    pub const START_BACKUP: &str = "db/startBackup";
    pub const START_RESTORE: &str = "db/startRestore";
    pub const CANCEL_JOB: &str = "db/cancelJob";
    pub const JOB_EVENT: &str = "db/jobEvent";
    pub const CANCEL: &str = "db/cancel";
    pub const DISPOSE_RESULT: &str = "db/disposeResult";
    pub const PING: &str = "db/ping";
}

/// JSON-RPC numeric error codes used by the core. Clients branch on
/// [`ErrorData::code`] instead.
pub mod rpc_codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    /// LSP `ServerNotInitialized`.
    pub const SERVER_NOT_INITIALIZED: i64 = -32002;
    /// Application errors (database failures and friends).
    pub const SERVER_ERROR: i64 = -32000;
}
