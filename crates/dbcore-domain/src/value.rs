//! The engine-neutral value model for result cells.

use time::{Date, OffsetDateTime, PrimitiveDateTime, Time};
use uuid::Uuid;

/// Text form of an unknown or extension database value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherValue {
    pub type_name: String,
    pub text: String,
}

/// One cell of a result row.
///
/// Drivers map engine types onto these variants. Exact numerics never pass
/// through `f64`, and unknown or extension types fall back to
/// [`CellValue::Other`] so the client can still display them.
#[derive(Debug, Clone, PartialEq)]
pub enum CellValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    /// Exact decimal text as the server sent it. Never parsed into a float.
    Decimal(String),
    Text(String),
    Bytes(Vec<u8>),
    Json(String),
    Uuid(Uuid),
    Date(Date),
    Time(Time),
    Timestamp(PrimitiveDateTime),
    TimestampTz(OffsetDateTime),
    Array(Vec<CellValue>),
    /// Unknown or extension type rendered as the server's text form.
    /// Boxed so every other variant stays compact (<= 32 bytes).
    Other(Box<OtherValue>),
}

/// One result row, positionally aligned with the result's columns.
pub type ResultRow = Vec<CellValue>;

impl CellValue {
    /// Builds an [`Self::Other`] value for an unknown or extension database type.
    #[must_use]
    pub fn other(type_name: impl Into<String>, text: impl Into<String>) -> Self {
        Self::Other(Box::new(OtherValue {
            type_name: type_name.into(),
            text: text.into(),
        }))
    }

    /// Rough in-memory footprint in bytes, used for memory budgeting.
    #[must_use]
    pub fn approx_size(&self) -> usize {
        let heap = match self {
            Self::Decimal(s) | Self::Text(s) | Self::Json(s) => s.len(),
            Self::Bytes(b) => b.len(),
            Self::Array(items) => items.iter().map(Self::approx_size).sum(),
            Self::Other(other) => {
                size_of::<OtherValue>() + other.type_name.len() + other.text.len()
            }
            _ => 0,
        };
        size_of::<Self>() + heap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_value_stays_compact() {
        assert!(size_of::<CellValue>() <= 32);
    }

    #[test]
    fn approx_size_counts_heap_payload() {
        let base = size_of::<CellValue>();
        assert_eq!(CellValue::Null.approx_size(), base);
        assert_eq!(CellValue::Text("abcd".into()).approx_size(), base + 4);
        assert_eq!(
            CellValue::Array(vec![CellValue::Bytes(vec![0; 3]), CellValue::Int(1)]).approx_size(),
            base + (base + 3) + base
        );
        assert_eq!(
            CellValue::other("point", "(1,2)").approx_size(),
            base + size_of::<OtherValue>() + 5 + 5
        );
    }
}
