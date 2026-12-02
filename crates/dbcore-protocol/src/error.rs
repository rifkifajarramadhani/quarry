//! Error payloads with stable codes.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use dbcore_domain::{DbError, ErrorCode as DomainCode};

/// Stable error codes. The UI branches on these, never on message text.
/// Add codes; never rename them within a protocol major version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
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
    SshHostUntrusted,
    SshHostKeyChanged,
    /// The request was malformed or asked for something the core refuses,
    /// such as a page larger than the limit.
    InvalidParams,
    /// The referenced result no longer exists.
    NotFound,
    /// The client and core speak incompatible protocol versions.
    UnsupportedProtocol,
    /// The method is unknown to this core.
    MethodNotFound,
}

impl From<DomainCode> for ErrorCode {
    fn from(code: DomainCode) -> Self {
        match code {
            DomainCode::AuthFailed => Self::AuthFailed,
            DomainCode::Network => Self::Network,
            DomainCode::Tls => Self::Tls,
            DomainCode::Timeout => Self::Timeout,
            DomainCode::SqlError => Self::SqlError,
            DomainCode::Cancelled => Self::Cancelled,
            DomainCode::SessionLost => Self::SessionLost,
            DomainCode::ConfirmationRequired => Self::ConfirmationRequired,
            DomainCode::Internal => Self::Internal,
        }
    }
}

/// The `data` member of a JSON-RPC error response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ErrorData {
    pub code: ErrorCode,
    pub sqlstate: Option<String>,
    pub position: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub ssh_fingerprint: Option<String>,
}

/// A failure reported inside a `db/queryEvent` notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct QueryError {
    pub code: ErrorCode,
    pub message: String,
    pub sqlstate: Option<String>,
    pub position: Option<u32>,
}

impl From<&DbError> for QueryError {
    fn from(err: &DbError) -> Self {
        Self {
            code: err.code.into(),
            message: err.message.clone(),
            sqlstate: err.sqlstate.clone(),
            position: err.position,
        }
    }
}

impl From<&DbError> for ErrorData {
    fn from(err: &DbError) -> Self {
        Self {
            code: err.code.into(),
            sqlstate: err.sqlstate.clone(),
            position: err.position,
            ssh_fingerprint: None,
        }
    }
}
