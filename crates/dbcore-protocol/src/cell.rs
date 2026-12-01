//! Wire encoding of result cells.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use dbcore_domain::CellValue;
use time::format_description::FormatItem;
use time::macros::format_description;
use time::{Date, OffsetDateTime, PrimitiveDateTime, Time};

/// Largest integer JavaScript represents exactly: 2^53 - 1.
pub const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

/// Bytes of a binary value included as a hex preview.
pub const BINARY_PREVIEW_BYTES: usize = 64;

/// Text cells longer than this many UTF-8 bytes are cut in row pages; the
/// full value is available through `db/fetchCell`. One huge cell must not
/// freeze the grid.
pub const MAX_CELL_BYTES: usize = 64 * 1024;

/// `db/fetchCell` returns at most this much text.
pub const MAX_INSPECT_TEXT_BYTES: usize = 16 * 1024 * 1024;

/// `db/fetchCell` renders at most this many bytes of a binary value as hex.
pub const MAX_INSPECT_BINARY_BYTES: usize = 1024 * 1024;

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
    /// A text value longer than [`MAX_CELL_BYTES`], cut for the page.
    Truncated(TruncatedText),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct TruncatedText {
    /// Full length in UTF-8 bytes.
    #[ts(type = "number")]
    pub len: u64,
    /// The first [`MAX_CELL_BYTES`] bytes, cut at a character boundary.
    pub preview: String,
    /// Always `true`; marks the shape for clients.
    pub truncated: bool,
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
const TIMESTAMP_TZ_WITH_SECONDS: &[FormatItem<'_>] = format_description!(
    "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond][offset_hour sign:mandatory]:[offset_minute]:[offset_second]"
);

impl From<&CellValue> for Cell {
    fn from(value: &CellValue) -> Self {
        match value {
            CellValue::Null => Self::Null,
            CellValue::Bool(b) => Self::Bool(*b),
            CellValue::Int(i) if (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(i) => {
                Self::Int(*i)
            }
            CellValue::Int(i) => Self::Text(i.to_string()),
            CellValue::Float(f) if f.is_finite() => Self::Float(*f),
            CellValue::Float(f) => Self::Text(non_finite(*f).to_owned()),
            CellValue::Decimal(s) | CellValue::Text(s) | CellValue::Json(s) => text_cell(s),
            CellValue::Bytes(bytes) => Self::Binary(binary_preview(bytes)),
            CellValue::Uuid(u) => Self::Text(u.hyphenated().to_string()),
            CellValue::Date(d) => Self::Text(format_date(*d)),
            CellValue::Time(t) => Self::Text(format_time(*t)),
            CellValue::Timestamp(ts) => Self::Text(format_timestamp(*ts)),
            CellValue::TimestampTz(ts) => Self::Text(format_timestamp_tz(*ts)),
            CellValue::Array(items) => text_cell(&array_text(items)),
            CellValue::Other(other) => text_cell(&other.text),
        }
    }
}

/// A text cell, cut when longer than [`MAX_CELL_BYTES`].
fn text_cell(text: &str) -> Cell {
    if text.len() <= MAX_CELL_BYTES {
        return Cell::Text(text.to_owned());
    }
    Cell::Truncated(TruncatedText {
        len: text.len() as u64,
        preview: cut(text, MAX_CELL_BYTES).to_owned(),
        truncated: true,
    })
}

/// The longest prefix of `text` within `max` bytes that ends on a character
/// boundary.
fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A whole cell for `db/fetchCell`, within the inspection limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct FullCell {
    /// The value as text, or `None` for SQL `NULL`. Binary values are
    /// lower-case hex.
    pub text: Option<String>,
    pub binary: bool,
    /// Full length in bytes (UTF-8 for text).
    #[ts(type = "number")]
    pub len: u64,
    /// `text` stops short of the full value.
    pub truncated: bool,
}

impl From<&CellValue> for FullCell {
    fn from(value: &CellValue) -> Self {
        match value {
            CellValue::Null => Self {
                text: None,
                binary: false,
                len: 0,
                truncated: false,
            },
            CellValue::Bytes(bytes) => {
                let shown = &bytes[..bytes.len().min(MAX_INSPECT_BINARY_BYTES)];
                Self {
                    text: Some(encode_hex(shown)),
                    binary: true,
                    len: bytes.len() as u64,
                    truncated: shown.len() < bytes.len(),
                }
            }
            CellValue::Decimal(s) | CellValue::Text(s) | CellValue::Json(s) => full_text(s),
            CellValue::Array(items) => full_text(&array_text(items)),
            CellValue::Other(other) => full_text(&other.text),
            other => match Cell::from(other) {
                Cell::Text(text) => full_text(&text),
                Cell::Bool(b) => full_text(if b { "true" } else { "false" }),
                Cell::Int(i) => full_text(&i.to_string()),
                Cell::Float(f) => full_text(&f.to_string()),
                Cell::Null | Cell::Binary(_) | Cell::Truncated(_) => full_text(""),
            },
        }
    }
}

fn full_text(text: &str) -> FullCell {
    let shown = cut(text, MAX_INSPECT_TEXT_BYTES);
    FullCell {
        text: Some(shown.to_owned()),
        binary: false,
        len: text.len() as u64,
        truncated: shown.len() < text.len(),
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

fn encode_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 0x0f)] as char);
    }
    out
}

fn binary_preview(bytes: &[u8]) -> BinaryPreview {
    let shown = &bytes[..bytes.len().min(BINARY_PREVIEW_BYTES)];
    BinaryPreview {
        len: bytes.len() as u64,
        preview_hex: encode_hex(shown),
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
    let fmt = if ts.offset().seconds_past_minute() == 0 {
        TIMESTAMP_TZ
    } else {
        TIMESTAMP_TZ_WITH_SECONDS
    };
    ts.format(fmt).unwrap_or_else(|_| ts.to_string())
}

/// Renders an array as JSON text, preserving nested arrays as arrays rather
/// than double-encoded strings and keeping full element text.
fn array_text(items: &[CellValue]) -> String {
    let values: Vec<serde_json::Value> = items.iter().map(array_element_json).collect();
    serde_json::to_string(&values).unwrap_or_else(|_| String::from("[]"))
}

fn array_element_json(value: &CellValue) -> serde_json::Value {
    use serde_json::Value;
    match value {
        CellValue::Null => Value::Null,
        CellValue::Bool(b) => Value::Bool(*b),
        CellValue::Int(i) if (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(i) => {
            Value::Number((*i).into())
        }
        CellValue::Int(i) => Value::String(i.to_string()),
        CellValue::Float(f) => serde_json::Number::from_f64(*f)
            .map_or_else(|| Value::String(non_finite(*f).to_owned()), Value::Number),
        CellValue::Decimal(s) | CellValue::Text(s) | CellValue::Json(s) => Value::String(s.clone()),
        CellValue::Bytes(bytes) => Value::String(format!("\\x{}", encode_hex(bytes))),
        CellValue::Uuid(u) => Value::String(u.hyphenated().to_string()),
        CellValue::Date(d) => Value::String(format_date(*d)),
        CellValue::Time(t) => Value::String(format_time(*t)),
        CellValue::Timestamp(ts) => Value::String(format_timestamp(*ts)),
        CellValue::TimestampTz(ts) => Value::String(format_timestamp_tz(*ts)),
        CellValue::Array(items) => Value::Array(items.iter().map(array_element_json).collect()),
        CellValue::Other(other) => Value::String(other.text.clone()),
    }
}

#[cfg(test)]
mod tests {
    use dbcore_domain::uuid::Uuid;
    use time::macros::{date, datetime, time};

    use super::*;

    fn json(value: &CellValue) -> String {
        serde_json::to_string(&Cell::from(value)).unwrap()
    }

    #[test]
    fn keeps_unsafe_integers_and_decimals_exact() {
        assert_eq!(json(&CellValue::Int(MAX_SAFE_INTEGER)), "9007199254740991");
        assert_eq!(
            json(&CellValue::Int(MAX_SAFE_INTEGER + 2)),
            "\"9007199254740993\""
        );
        assert_eq!(json(&CellValue::Int(i64::MIN)), "\"-9223372036854775808\"");
        assert_eq!(
            json(&CellValue::Decimal("12345678901234567890.0001".into())),
            "\"12345678901234567890.0001\""
        );
    }

    #[test]
    fn encodes_scalars() {
        assert_eq!(json(&CellValue::Null), "null");
        assert_eq!(json(&CellValue::Bool(true)), "true");
        assert_eq!(json(&CellValue::Float(2.5)), "2.5");
        assert_eq!(json(&CellValue::Float(f64::NAN)), "\"NaN\"");
        assert_eq!(json(&CellValue::Float(f64::NEG_INFINITY)), "\"-Infinity\"");
        assert_eq!(json(&CellValue::Text("<script>".into())), "\"<script>\"");
        assert_eq!(
            json(&CellValue::Uuid(Uuid::nil())),
            "\"00000000-0000-0000-0000-000000000000\""
        );
    }

    #[test]
    fn previews_binary_values() {
        let cell = Cell::from(&CellValue::Bytes((0..=255).collect()));
        let Cell::Binary(preview) = cell else {
            panic!("expected binary");
        };
        assert_eq!(preview.len, 256);
        assert_eq!(preview.preview_hex.len(), BINARY_PREVIEW_BYTES * 2);
        assert!(preview.preview_hex.starts_with("000102"));
    }

    #[test]
    fn formats_temporal_values_as_iso_8601() {
        assert_eq!(
            json(&CellValue::Date(date!(2026 - 11 - 30))),
            "\"2026-11-30\""
        );
        assert_eq!(json(&CellValue::Time(time!(07:08:09.5))), "\"07:08:09.5\"");
        assert_eq!(
            json(&CellValue::Timestamp(datetime!(2026-01-02 03:04:05))),
            "\"2026-01-02T03:04:05.0\""
        );
        assert_eq!(
            json(&CellValue::TimestampTz(
                datetime!(2026-01-02 03:04:05 +07:00)
            )),
            "\"2026-01-02T03:04:05.0+07:00\""
        );
    }

    #[test]
    fn renders_arrays_and_unknown_types_as_text() {
        assert_eq!(
            json(&CellValue::Array(vec![CellValue::Int(1), CellValue::Null])),
            "\"[1,null]\""
        );
        assert_eq!(
            json(&CellValue::other("geometry", "POINT(1 2)")),
            "\"POINT(1 2)\""
        );
    }

    #[test]
    fn cuts_long_text_at_a_character_boundary() {
        let short = "é".repeat(MAX_CELL_BYTES / 2);
        assert_eq!(
            Cell::from(&CellValue::Text(short.clone())),
            Cell::Text(short)
        );

        // One byte over the limit, with a two-byte character straddling it.
        let long = format!("a{}", "é".repeat(MAX_CELL_BYTES / 2));
        let Cell::Truncated(cut) = Cell::from(&CellValue::Json(long.clone())) else {
            panic!("expected a truncated cell");
        };
        assert_eq!(cut.len, long.len() as u64);
        assert!(cut.truncated);
        assert_eq!(cut.preview.len(), MAX_CELL_BYTES - 1);
        assert!(long.starts_with(&cut.preview));
        let wire = serde_json::to_value(Cell::Truncated(cut)).unwrap();
        assert_eq!(wire["truncated"], true);
        assert!(wire.get("previewHex").is_none());
    }

    #[test]
    fn full_cells_carry_whole_values_within_limits() {
        let big = "x".repeat(MAX_CELL_BYTES * 3);
        let full = FullCell::from(&CellValue::Text(big.clone()));
        assert_eq!(full.text.as_deref(), Some(big.as_str()));
        assert!(!full.truncated && !full.binary);

        let blob = FullCell::from(&CellValue::Bytes(vec![0xab; MAX_INSPECT_BINARY_BYTES + 1]));
        assert!(blob.binary && blob.truncated);
        assert_eq!(blob.len, MAX_INSPECT_BINARY_BYTES as u64 + 1);
        assert_eq!(blob.text.unwrap().len(), MAX_INSPECT_BINARY_BYTES * 2);

        assert_eq!(FullCell::from(&CellValue::Null).text, None);
        assert_eq!(
            FullCell::from(&CellValue::Int(MAX_SAFE_INTEGER + 2))
                .text
                .as_deref(),
            Some("9007199254740993")
        );
        assert_eq!(
            FullCell::from(&CellValue::Bool(true)).text.as_deref(),
            Some("true")
        );

        // Large arrays exceeding MAX_CELL_BYTES must retain their full JSON
        // text in FullCell instead of falling through to "".
        let large_array = CellValue::Array(vec![CellValue::Text("a".repeat(MAX_CELL_BYTES + 10))]);
        let full_arr = FullCell::from(&large_array);
        assert!(!full_arr.binary && !full_arr.truncated);
        assert!(full_arr.len as usize > MAX_CELL_BYTES);
        assert!(full_arr.text.unwrap().starts_with("[\"aaaa"));

        // Nested arrays render as nested JSON arrays, not double-encoded strings.
        let nested = CellValue::Array(vec![CellValue::Array(vec![
            CellValue::Int(1),
            CellValue::Null,
        ])]);
        assert_eq!(json(&nested), "\"[[1,null]]\"");

        // Sub-minute timezone offsets are preserved.
        let lmt = datetime!(1900-01-01 12:00:00 +00:09:21);
        assert_eq!(
            json(&CellValue::TimestampTz(lmt)),
            "\"1900-01-01T12:00:00.0+00:09:21\""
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
            Cell::Truncated(TruncatedText {
                len: 70_000,
                preview: "abc".into(),
                truncated: true,
            }),
        ];
        let text = serde_json::to_string(&cells).unwrap();
        let back: Vec<Cell> = serde_json::from_str(&text).unwrap();
        assert_eq!(back, cells);
    }
}
