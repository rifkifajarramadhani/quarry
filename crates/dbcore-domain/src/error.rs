//! Typed errors with stable codes that the UI can branch on.

use std::fmt;

/// Stable error codes. The wire format and the UI depend on these names, so
/// add new codes instead of renaming existing ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    AuthFailed,
    Network,
    Tls,
    Timeout,
    SqlError,
    Cancelled,
    SessionLost,
    Internal,
    ConfirmationRequired,
}

impl ErrorCode {
    /// The stable wire name, for example `SQL_ERROR`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthFailed => "AUTH_FAILED",
            Self::Network => "NETWORK",
            Self::Tls => "TLS",
            Self::Timeout => "TIMEOUT",
            Self::SqlError => "SQL_ERROR",
            Self::Cancelled => "CANCELLED",
            Self::SessionLost => "SESSION_LOST",
            Self::ConfirmationRequired => "CONFIRMATION_REQUIRED",
            Self::Internal => "INTERNAL",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A database or engine failure.
///
/// `message` must never contain credentials. Drivers build it from the
/// server's diagnostic, which does not echo passwords.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct DbError {
    pub code: ErrorCode,
    pub message: String,
    /// SQLSTATE or the engine's equivalent extended code, when known.
    pub sqlstate: Option<String>,
    /// Character position of the error in the statement, when known.
    pub position: Option<u32>,
}

impl DbError {
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            sqlstate: None,
            position: None,
        }
    }

    #[must_use]
    pub fn sql(message: impl Into<String>, sqlstate: Option<String>) -> Self {
        Self {
            sqlstate,
            ..Self::new(ErrorCode::SqlError, message)
        }
    }

    #[must_use]
    pub fn cancelled() -> Self {
        Self::new(ErrorCode::Cancelled, "query cancelled")
    }

    #[must_use]
    pub fn session_lost(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::SessionLost, message)
    }

    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }
}

/// Why a [`crate::RowSink`] refused more data. The driver stops reading when it
/// sees any of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SinkError {
    #[error("the query was cancelled")]
    Cancelled,
    #[error("the result row cap was reached")]
    CapReached,
    #[error("the result consumer is gone")]
    Closed,
}

impl From<SinkError> for DbError {
    fn from(err: SinkError) -> Self {
        match err {
            SinkError::Cancelled => Self::cancelled(),
            // The caller owns the sink and knows whether the stop was a cap or
            // a closed consumer; it decides the final outcome.
            SinkError::CapReached | SinkError::Closed => {
                Self::new(ErrorCode::Cancelled, err.to_string())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_have_stable_wire_names() {
        let all = [
            (ErrorCode::AuthFailed, "AUTH_FAILED"),
            (ErrorCode::Network, "NETWORK"),
            (ErrorCode::Tls, "TLS"),
            (ErrorCode::Timeout, "TIMEOUT"),
            (ErrorCode::SqlError, "SQL_ERROR"),
            (ErrorCode::Cancelled, "CANCELLED"),
            (ErrorCode::SessionLost, "SESSION_LOST"),
            (ErrorCode::Internal, "INTERNAL"),
        ];
        for (code, name) in all {
            assert_eq!(code.as_str(), name);
        }
    }

    #[test]
    fn sink_errors_stop_as_cancellation() {
        assert_eq!(
            DbError::from(SinkError::Cancelled).code,
            ErrorCode::Cancelled
        );
        assert_eq!(
            DbError::from(SinkError::CapReached).code,
            ErrorCode::Cancelled
        );
    }
}
