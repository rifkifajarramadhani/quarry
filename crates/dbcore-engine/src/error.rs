//! Engine-level failures, separate from database errors.

use dbcore_domain::DbError;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Db(#[from] DbError),
    /// The session does not exist (closed, failed, or from an earlier core).
    #[error("session {0} is not open")]
    SessionNotFound(String),
    /// The result does not exist (disposed, evicted, or from an earlier core).
    #[error("result {0} is not available")]
    ResultNotFound(String),
    #[error("no driver is registered for {0}")]
    DriverUnavailable(&'static str),
    /// Result storage failed, for example a full disk while spilling.
    #[error("{0}")]
    Storage(String),
    /// The request is well-formed but cannot be served as asked.
    #[error("{0}")]
    InvalidRequest(String),
}
