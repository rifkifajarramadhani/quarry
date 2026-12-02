//! JSON-RPC 2.0 envelopes and error mapping.

use dbcore_engine::EngineError;
use dbcore_protocol::{ErrorCode, ErrorData, rpc_codes};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Any incoming message. Requests have `id` and `method`; notifications have
/// only `method`; responses (to server requests, unused here) have `id` only.
#[derive(Debug, Deserialize)]
pub struct Incoming {
    #[serde(default)]
    pub id: Option<Value>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub params: Option<Value>,
}

#[derive(Debug, Serialize)]
pub struct Response {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, error: RpcError) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(error),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Notification<'a, T: Serialize> {
    pub jsonrpc: &'static str,
    pub method: &'a str,
    pub params: T,
}

#[derive(Debug, Clone, Serialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: ErrorData,
}

impl RpcError {
    pub fn new(rpc_code: i64, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code: rpc_code,
            message: message.into(),
            data: ErrorData {
                code,
                sqlstate: None,
                position: None,
                ssh_fingerprint: None,
            },
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(rpc_codes::INVALID_PARAMS, ErrorCode::InvalidParams, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(rpc_codes::INTERNAL_ERROR, ErrorCode::Internal, message)
    }
}

impl From<EngineError> for RpcError {
    fn from(err: EngineError) -> Self {
        match err {
            EngineError::Db(db) => Self {
                code: rpc_codes::SERVER_ERROR,
                message: db.message.clone(),
                data: ErrorData::from(&db),
            },
            EngineError::SessionNotFound(_) => Self::new(
                rpc_codes::SERVER_ERROR,
                ErrorCode::SessionLost,
                err.to_string(),
            ),
            EngineError::ResultNotFound(_) => Self::new(
                rpc_codes::SERVER_ERROR,
                ErrorCode::NotFound,
                err.to_string(),
            ),
            EngineError::Storage(_) => Self::internal(err.to_string()),
            EngineError::DriverUnavailable(_) | EngineError::InvalidRequest(_) => {
                Self::invalid_params(err.to_string())
            }
        }
    }
}
