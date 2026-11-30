//! Wire encoding of result cells.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use dbcore_domain::Value;
use time::format_description::FormatItem;
use time::macros::format_description;
use time::{Date, OffsetDateTime, PrimitiveDateTime, Time};

/// Largest integer JavaScript represents exactly: 2^53 - 1.
pub const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

/// Bytes of a binary value included as a hex preview.
pub const BINARY_PREVIEW_BYTES: usize = 64;

/// One cell in a row page.
///
/// Integers outside JavaScript's safe range, decimals, temporal values, and
/// unknown types travel as strings so nothing loses precision in JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(untagged)]
pub enum Cell {
    Null,
    Bool(bool),
    Int(#[ts(type = "number")] i64),
    Float(f64),
    Text(String),
    Binary(BinaryPreview),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BinaryPreview {
    /// Full length in bytes.
    #[ts(type = "number")]
    pub len: u64,
    /// Lower-case hex of the first [`BINARY_PREVIEW_BYTES`] bytes.
    pub preview_hex: String,
}

const DATE: &[FormatItem<'_>] = format_description!("[year]-[month]-[day]");
const TIME: &[FormatItem<'_>] = format_description!("[hour]:[minute]:[second].[subsecond]");
const TIMESTAMP: &[FormatItem<'_>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond]");
const TIMESTAMP_TZ: &[FormatItem<'_>] = format_description!(
    "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond][offset_hour sign:mandatory]:[offset_minute]"
);

impl From<&Value> for Cell {
    fn from(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Int(i) if (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(i) => Self::Int(*i),
            Value::Int(i) => Self::Text(i.to_string()),
            Value::Float(f) if f.is_finite() => Self::Float(*f),
            Value::Float(f) => Self::Text(non_finite(*f).to_owned()),
            Value::Decimal(s) | Value::Text(s) | Value::Json(s) => Self::Text(s.clone()),
            Value::Bytes(bytes) => Self::Binary(binary_preview(bytes)),
            Value::Uuid(u) => Self::Text(u.hyphenated().to_string()),
            Value::Date(d) => Self::Text(format_date(*d)),
            Value::Time(t) => Self::Text(format_time(*t)),
            Value::Timestamp(ts) => Self::Text(format_timestamp(*ts)),
            Value::TimestampTz(ts) => Self::Text(format_timestamp_tz(*ts)),
            Value::Array(items) => Self::Text(array_text(items)),
            Value::Other { text, .. } => Self::Text(text.clone()),
        }
    }
}

fn non_finite(f: f64) -> &'static str {
    if f.is_nan() {
        "NaN"
    } else if f.is_sign_positive() {
        "Infinity"
    } else {
        "-Infinity"
    }
}

fn binary_preview(bytes: &[u8]) -> BinaryPreview {
    use std::fmt::Write as _;
    let mut preview_hex = String::with_capacity(BINARY_PREVIEW_BYTES * 2);
    for b in bytes.iter().take(BINARY_PREVIEW_BYTES) {
        let _ = write!(preview_hex, "{b:02x}");
    }
    BinaryPreview {
        len: bytes.len() as u64,
        preview_hex,
    }
}

// Formatting with a valid, static description only fails for values the
// description cannot represent (such as years beyond 9999); fall back to the
// type's own rendering instead of dropping the value.
fn format_date(d: Date) -> String {
    d.format(DATE).unwrap_or_else(|_| d.to_string())
}

fn format_time(t: Time) -> String {
    t.format(TIME).unwrap_or_else(|_| t.to_string())
}

fn format_timestamp(ts: PrimitiveDateTime) -> String {
    ts.format(TIMESTAMP).unwrap_or_else(|_| ts.to_string())
}

fn format_timestamp_tz(ts: OffsetDateTime) -> String {
    ts.format(TIMESTAMP_TZ).unwrap_or_else(|_| ts.to_string())
}

/// Renders an array as JSON text, using the same cell rules for elements.
fn array_text(items: &[Value]) -> String {
    let cells: Vec<Cell> = items.iter().map(Cell::from).collect();
    serde_json::to_string(&cells).unwrap_or_else(|_| String::from("[]"))
}

#[cfg(test)]
mod tests {
    use dbcore_domain::uuid::Uuid;
    use time::macros::{date, datetime, time};

    use super::*;

    fn json(value: &Value) -> String {
        serde_json::to_string(&Cell::from(value)).unwrap()
    }

    #[test]
    fn keeps_unsafe_integers_and_decimals_exact() {
        assert_eq!(json(&Value::Int(MAX_SAFE_INTEGER)), "9007199254740991");
        assert_eq!(
            json(&Value::Int(MAX_SAFE_INTEGER + 2)),
            "\"9007199254740993\""
        );
        assert_eq!(json(&Value::Int(i64::MIN)), "\"-9223372036854775808\"");
        assert_eq!(
            json(&Value::Decimal("12345678901234567890.0001".into())),
            "\"12345678901234567890.0001\""
        );
    }

    #[test]
    fn encodes_scalars() {
        assert_eq!(json(&Value::Null), "null");
        assert_eq!(json(&Value::Bool(true)), "true");
        assert_eq!(json(&Value::Float(2.5)), "2.5");
        assert_eq!(json(&Value::Float(f64::NAN)), "\"NaN\"");
        assert_eq!(json(&Value::Float(f64::NEG_INFINITY)), "\"-Infinity\"");
        assert_eq!(json(&Value::Text("<script>".into())), "\"<script>\"");
        assert_eq!(
            json(&Value::Uuid(Uuid::nil())),
            "\"00000000-0000-0000-0000-000000000000\""
        );
    }

    #[test]
    fn previews_binary_values() {
        let cell = Cell::from(&Value::Bytes((0..=255).collect()));
        let Cell::Binary(preview) = cell else {
            panic!("expected binary");
        };
        assert_eq!(preview.len, 256);
        assert_eq!(preview.preview_hex.len(), BINARY_PREVIEW_BYTES * 2);
        assert!(preview.preview_hex.starts_with("000102"));
    }

    #[test]
    fn formats_temporal_values_as_iso_8601() {
        assert_eq!(json(&Value::Date(date!(2026 - 11 - 30))), "\"2026-11-30\"");
        assert_eq!(json(&Value::Time(time!(07:08:09.5))), "\"07:08:09.5\"");
        assert_eq!(
            json(&Value::Timestamp(datetime!(2026-01-02 03:04:05))),
            "\"2026-01-02T03:04:05.0\""
        );
        assert_eq!(
            json(&Value::TimestampTz(datetime!(2026-01-02 03:04:05 +07:00))),
            "\"2026-01-02T03:04:05.0+07:00\""
        );
    }

    #[test]
    fn renders_arrays_and_unknown_types_as_text() {
        assert_eq!(
            json(&Value::Array(vec![Value::Int(1), Value::Null])),
            "\"[1,null]\""
        );
        assert_eq!(
            json(&Value::Other {
                type_name: "geometry".into(),
                text: "POINT(1 2)".into()
            }),
            "\"POINT(1 2)\""
        );
    }

    #[test]
    fn cells_round_trip_through_json() {
        let cells = vec![
            Cell::Null,
            Cell::Bool(false),
            Cell::Int(-3),
            Cell::Float(0.5),
            Cell::Text("x".into()),
            Cell::Binary(BinaryPreview {
                len: 2,
                preview_hex: "00ff".into(),
            }),
        ];
        let text = serde_json::to_string(&cells).unwrap();
        let back: Vec<Cell> = serde_json::from_str(&text).unwrap();
        assert_eq!(back, cells);
    }
}
