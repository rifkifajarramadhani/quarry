//! Query lifecycle events that the transport forwards to the client.

use std::time::Duration;

use dbcore_domain::{ColumnMeta, DbError, Notice};
use dbcore_sql::StatementKind;

use crate::ids::{QueryId, ResultId};

#[derive(Debug, Clone, PartialEq)]
pub struct QueryEvent {
    pub query_id: QueryId,
    pub kind: QueryEventKind,
}

/// Events for one `db/execute` call, which runs one or more statements in
/// order. `statement` fields are indexes into
/// [`crate::ExecuteAccepted::statements`].
#[derive(Debug, Clone, PartialEq)]
pub enum QueryEventKind {
    /// The session started running the first statement.
    Started,
    StatementStarted {
        statement: usize,
        kind: StatementKind,
    },
    /// The statement returns rows; they will be stored under `result_id`.
    Columns {
        statement: usize,
        result_id: ResultId,
        columns: Vec<ColumnMeta>,
    },
    /// Rows stored so far. Emitted at most every [`PROGRESS_INTERVAL`].
    Progress {
        statement: usize,
        result_id: ResultId,
        rows: u64,
        elapsed: Duration,
    },
    /// A server notice raised while the statement ran.
    Notice { statement: usize, notice: Notice },
    /// One statement ended. A failed statement ends the script, and a
    /// [`QueryEventKind::Failed`] follows.
    StatementDone {
        statement: usize,
        /// Present when the statement returned rows.
        result_id: Option<ResultId>,
        rows: u64,
        rows_affected: Option<u64>,
        elapsed: Duration,
        /// The row cap stopped the read early.
        truncated: bool,
        error: Option<DbError>,
    },
    /// Every statement ran. Summarizes the script: the last result, the
    /// total affected rows, and whether any result was truncated.
    Finished {
        result_id: Option<ResultId>,
        rows: u64,
        rows_affected: Option<u64>,
        elapsed: Duration,
        truncated: bool,
    },
    /// The query stopped early: an error, a cancel, or a lost session.
    Failed {
        error: DbError,
        elapsed: Duration,
        /// The statement that failed, when one had started.
        statement: Option<usize>,
    },
}

/// Minimum spacing between progress events for one query.
pub const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// Receives events. Implementations must not block: the session actor calls
/// this inline.
pub trait QueryEventSink: Send + Sync + 'static {
    fn emit(&self, event: QueryEvent);
}
