//! The engine-neutral value model for result cells.

use time::{Date, OffsetDateTime, PrimitiveDateTime, Time};
use uuid::Uuid;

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
    Other {
        type_name: String,
        text: String,
    },
}

/// One result row, positionally aligned with the result's columns.
pub type ResultRow = Vec<CellValue>;

impl CellValue {
    /// Rough in-memory footprint in bytes, used for memory budgeting.
    #[must_use]
    pub fn approx_size(&self) -> usize {
        let heap = match self {
            Self::Decimal(s) | Self::Text(s) | Self::Json(s) => s.len(),
            Self::Bytes(b) => b.len(),
            Self::Array(items) => items.iter().map(Self::approx_size).sum(),
            Self::Other { type_name, text } => type_name.len() + text.len(),
            _ => 0,
        };
        size_of::<Self>() + heap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approx_size_counts_heap_payload() {
        let base = size_of::<CellValue>();
        assert_eq!(CellValue::Null.approx_size(), base);
        assert_eq!(CellValue::Text("abcd".into()).approx_size(), base + 4);
        assert_eq!(
            CellValue::Array(vec![CellValue::Bytes(vec![0; 3]), CellValue::Int(1)]).approx_size(),
            base + (base + 3) + base
        );
    }
}
