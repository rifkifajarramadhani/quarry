//! Query lifecycle events that the transport forwards to the client.

use std::time::Duration;

use dbcore_domain::{ColumnMeta, DbError};

use crate::ids::{QueryId, ResultId};

#[derive(Debug, Clone, PartialEq)]
pub struct QueryEvent {
    pub query_id: QueryId,
    pub kind: QueryEventKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum QueryEventKind {
    /// The session started running the statement.
    Started,
    /// The statement returns rows; they will be stored under `result_id`.
    Columns {
        result_id: ResultId,
        columns: Vec<ColumnMeta>,
    },
    /// Rows stored so far. Emitted at most every [`PROGRESS_INTERVAL`].
    Progress {
        result_id: ResultId,
        rows: u64,
        elapsed: Duration,
    },
    Finished {
        /// Present when the statement returned rows.
        result_id: Option<ResultId>,
        rows: u64,
        rows_affected: Option<u64>,
        elapsed: Duration,
        /// The row cap stopped the read early.
        truncated: bool,
    },
    Failed {
        error: DbError,
        elapsed: Duration,
    },
}

/// Minimum spacing between progress events for one query.
pub const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// Receives events. Implementations must not block: the session actor calls
/// this inline.
pub trait QueryEventSink: Send + Sync + 'static {
    fn emit(&self, event: QueryEvent);
}
