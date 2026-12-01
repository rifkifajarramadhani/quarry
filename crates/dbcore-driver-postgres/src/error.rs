//! Maps tokio-postgres errors onto stable domain error codes.

use std::error::Error as _;
use std::io;

use dbcore_domain::{DbError, ErrorCode};
use tokio_postgres::error::ErrorPosition;

/// Converts a tokio-postgres error. Server errors keep their SQLSTATE,
/// position, detail, and hint; messages never contain credentials.
pub(crate) fn map_error(err: &tokio_postgres::Error) -> DbError {
    if let Some(db) = err.as_db_error() {
        let sqlstate = db.code().code();
        let code = match sqlstate {
            // query_canceled
            "57014" => return DbError::cancelled(),
            // invalid_authorization_specification, invalid_password
            s if s.starts_with("28") => ErrorCode::AuthFailed,
            // connection_exception class, too_many_connections, shutdowns
            s if s.starts_with("08") || matches!(s, "53300" | "57P01" | "57P02" | "57P03") => {
                ErrorCode::Network
            }
            _ => ErrorCode::SqlError,
        };
        let mut message = db.message().to_owned();
        if let Some(detail) = db.detail() {
            message.push_str("\nDETAIL: ");
            message.push_str(detail);
        }
        if let Some(hint) = db.hint() {
            message.push_str("\nHINT: ");
            message.push_str(hint);
        }
        return DbError {
            code,
            message,
            sqlstate: Some(sqlstate.to_owned()),
            position: match db.position() {
                Some(ErrorPosition::Original(position)) => Some(*position),
                _ => None,
            },
        };
    }
    if err.is_closed() {
        return DbError::session_lost("the connection to the server was closed");
    }
    let message = err.to_string();
    let code = if is_tls(err) || message.contains("TLS") {
        ErrorCode::Tls
    } else if message.contains("password") {
        // Missing password or unsupported authentication method.
        ErrorCode::AuthFailed
    } else if is_io(err) {
        ErrorCode::Network
    } else {
        ErrorCode::Internal
    };
    DbError::new(code, message)
}

/// Whether a rustls error appears anywhere in the source chain. tokio-rustls
/// wraps it in an `io::Error`, whose payload `source()` skips.
fn is_tls(err: &tokio_postgres::Error) -> bool {
    let mut source = err.source();
    while let Some(current) = source {
        if current.is::<rustls::Error>() {
            return true;
        }
        if let Some(inner) = current
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            && inner.is::<rustls::Error>()
        {
            return true;
        }
        source = current.source();
    }
    false
}

fn is_io(err: &tokio_postgres::Error) -> bool {
    let mut source = err.source();
    while let Some(current) = source {
        if current.is::<io::Error>() {
            return true;
        }
        source = current.source();
    }
    false
}
