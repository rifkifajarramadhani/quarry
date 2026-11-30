//! Maps rusqlite errors onto stable domain error codes.

use dbcore_domain::{DbError, ErrorCode};
use rusqlite::ErrorCode as SqliteCode;

/// Converts a rusqlite error. SQLite has no SQLSTATE, so `sqlstate` stays
/// empty; the engine's message already names the failure.
pub(crate) fn map_error(err: rusqlite::Error) -> DbError {
    match err {
        rusqlite::Error::SqliteFailure(ffi, message) => from_ffi(ffi, message),
        rusqlite::Error::SqlInputError {
            error,
            msg,
            sql,
            offset,
        } => {
            let mut mapped = from_ffi(error, Some(msg));
            mapped.position = position_from_byte_offset(&sql, offset);
            mapped
        }
        rusqlite::Error::Empty => DbError::sql("the statement is empty", None),
        rusqlite::Error::MultipleStatement => DbError::sql(
            "the text contains more than one statement; run one statement at a time",
            None,
        ),
        other => DbError::internal(other.to_string()),
    }
}

fn from_ffi(ffi: rusqlite::ffi::Error, message: Option<String>) -> DbError {
    let message = message.unwrap_or_else(|| ffi.to_string());
    let code = match ffi.code {
        SqliteCode::OperationInterrupted => return DbError::cancelled(),
        SqliteCode::DatabaseBusy | SqliteCode::DatabaseLocked => ErrorCode::Timeout,
        SqliteCode::AuthorizationForStatementDenied | SqliteCode::PermissionDenied => {
            ErrorCode::AuthFailed
        }
        SqliteCode::InternalMalfunction | SqliteCode::ApiMisuse | SqliteCode::OutOfMemory => {
            ErrorCode::Internal
        }
        _ => ErrorCode::SqlError,
    };
    DbError::new(code, message)
}

/// Turns SQLite's byte offset into a 1-based character position, matching
/// how PostgreSQL reports positions.
fn position_from_byte_offset(sql: &str, offset: i32) -> Option<u32> {
    let offset = usize::try_from(offset).ok()?;
    let prefix = sql.get(..offset)?;
    u32::try_from(prefix.chars().count() + 1).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_count_characters_not_bytes() {
        assert_eq!(position_from_byte_offset("SELECT", 0), Some(1));
        // "é" is two bytes in UTF-8 but one character.
        assert_eq!(position_from_byte_offset("é x", 3), Some(3));
        assert_eq!(position_from_byte_offset("abc", -1), None);
        assert_eq!(position_from_byte_offset("abc", 99), None);
    }
}
