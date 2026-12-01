//! A compact binary encoding for spilled result chunks.
//!
//! Each value is a one-byte tag followed by a fixed-width or length-prefixed
//! payload, little-endian. The format only lives as long as one core process,
//! so it carries no version: a new build never reads an old spill file.

use dbcore_domain::time::{Date, PrimitiveDateTime, Time, UtcOffset};
use dbcore_domain::uuid::Uuid;
use dbcore_domain::{CellValue, ResultRow};

mod tag {
    pub const NULL: u8 = 0;
    pub const FALSE: u8 = 1;
    pub const TRUE: u8 = 2;
    pub const INT: u8 = 3;
    pub const FLOAT: u8 = 4;
    pub const DECIMAL: u8 = 5;
    pub const TEXT: u8 = 6;
    pub const BYTES: u8 = 7;
    pub const JSON: u8 = 8;
    pub const UUID: u8 = 9;
    pub const DATE: u8 = 10;
    pub const TIME: u8 = 11;
    pub const TIMESTAMP: u8 = 12;
    pub const TIMESTAMP_TZ: u8 = 13;
    pub const ARRAY: u8 = 14;
    pub const OTHER: u8 = 15;
}

/// The bytes of a spill chunk did not decode. Only file corruption or a
/// codec bug can cause this.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("corrupt spill chunk: {0}")]
pub struct CodecError(&'static str);

pub fn encode_rows(rows: &[ResultRow], out: &mut Vec<u8>) {
    put_len(out, rows.len());
    for row in rows {
        put_len(out, row.len());
        for value in row {
            encode_value(value, out);
        }
    }
}

pub fn decode_rows(bytes: &[u8]) -> Result<Vec<ResultRow>, CodecError> {
    let mut reader = Reader { bytes, pos: 0 };
    let count = reader.len()?;
    let mut rows = Vec::with_capacity(count.min(bytes.len()));
    for _ in 0..count {
        let width = reader.len()?;
        let mut row = Vec::with_capacity(width.min(bytes.len()));
        for _ in 0..width {
            row.push(reader.value(0)?);
        }
        rows.push(row);
    }
    if reader.pos != bytes.len() {
        return Err(CodecError("trailing bytes"));
    }
    Ok(rows)
}

fn put_len(out: &mut Vec<u8>, len: usize) {
    // Rows, cells, and strings above 4 GiB cannot occur: the driver could not
    // have materialized them first.
    let len = u32::try_from(len).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_len(out, bytes.len());
    out.extend_from_slice(bytes);
}

fn put_date(out: &mut Vec<u8>, date: Date) {
    out.extend_from_slice(&date.to_julian_day().to_le_bytes());
}

fn put_time(out: &mut Vec<u8>, time: Time) {
    let (h, m, s, nanos) = time.as_hms_nano();
    let total =
        (u64::from(h) * 3600 + u64::from(m) * 60 + u64::from(s)) * 1_000_000_000 + u64::from(nanos);
    out.extend_from_slice(&total.to_le_bytes());
}

fn encode_value(value: &CellValue, out: &mut Vec<u8>) {
    match value {
        CellValue::Null => out.push(tag::NULL),
        CellValue::Bool(false) => out.push(tag::FALSE),
        CellValue::Bool(true) => out.push(tag::TRUE),
        CellValue::Int(i) => {
            out.push(tag::INT);
            out.extend_from_slice(&i.to_le_bytes());
        }
        CellValue::Float(f) => {
            out.push(tag::FLOAT);
            out.extend_from_slice(&f.to_bits().to_le_bytes());
        }
        CellValue::Decimal(s) => {
            out.push(tag::DECIMAL);
            put_bytes(out, s.as_bytes());
        }
        CellValue::Text(s) => {
            out.push(tag::TEXT);
            put_bytes(out, s.as_bytes());
        }
        CellValue::Bytes(b) => {
            out.push(tag::BYTES);
            put_bytes(out, b);
        }
        CellValue::Json(s) => {
            out.push(tag::JSON);
            put_bytes(out, s.as_bytes());
        }
        CellValue::Uuid(u) => {
            out.push(tag::UUID);
            out.extend_from_slice(u.as_bytes());
        }
        CellValue::Date(d) => {
            out.push(tag::DATE);
            put_date(out, *d);
        }
        CellValue::Time(t) => {
            out.push(tag::TIME);
            put_time(out, *t);
        }
        CellValue::Timestamp(ts) => {
            out.push(tag::TIMESTAMP);
            put_date(out, ts.date());
            put_time(out, ts.time());
        }
        CellValue::TimestampTz(ts) => {
            out.push(tag::TIMESTAMP_TZ);
            put_date(out, ts.date());
            put_time(out, ts.time());
            out.extend_from_slice(&ts.offset().whole_seconds().to_le_bytes());
        }
        CellValue::Array(items) => {
            out.push(tag::ARRAY);
            put_len(out, items.len());
            for item in items {
                encode_value(item, out);
            }
        }
        CellValue::Other { type_name, text } => {
            out.push(tag::OTHER);
            put_bytes(out, type_name.as_bytes());
            put_bytes(out, text.as_bytes());
        }
    }
}

/// Nesting deeper than this is treated as corruption, which bounds recursion.
const MAX_DEPTH: u32 = 64;

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], CodecError> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|end| *end <= self.bytes.len())
            .ok_or(CodecError("truncated"))?;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], CodecError> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn len(&mut self) -> Result<usize, CodecError> {
        usize::try_from(u32::from_le_bytes(self.array()?)).map_err(|_| CodecError("length"))
    }

    fn string(&mut self) -> Result<String, CodecError> {
        let len = self.len()?;
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| CodecError("invalid UTF-8"))
    }

    fn date(&mut self) -> Result<Date, CodecError> {
        Date::from_julian_day(i32::from_le_bytes(self.array()?)).map_err(|_| CodecError("date"))
    }

    fn time(&mut self) -> Result<Time, CodecError> {
        let total = u64::from_le_bytes(self.array()?);
        let nanos = u32::try_from(total % 1_000_000_000).map_err(|_| CodecError("time"))?;
        let secs = total / 1_000_000_000;
        let narrow = |v: u64| u8::try_from(v).map_err(|_| CodecError("time"));
        Time::from_hms_nano(
            narrow(secs / 3600)?,
            narrow(secs / 60 % 60)?,
            narrow(secs % 60)?,
            nanos,
        )
        .map_err(|_| CodecError("time"))
    }

    fn value(&mut self, depth: u32) -> Result<CellValue, CodecError> {
        let [tag] = self.array()?;
        Ok(match tag {
            tag::NULL => CellValue::Null,
            tag::FALSE => CellValue::Bool(false),
            tag::TRUE => CellValue::Bool(true),
            tag::INT => CellValue::Int(i64::from_le_bytes(self.array()?)),
            tag::FLOAT => CellValue::Float(f64::from_bits(u64::from_le_bytes(self.array()?))),
            tag::DECIMAL => CellValue::Decimal(self.string()?),
            tag::TEXT => CellValue::Text(self.string()?),
            tag::BYTES => {
                let len = self.len()?;
                CellValue::Bytes(self.take(len)?.to_vec())
            }
            tag::JSON => CellValue::Json(self.string()?),
            tag::UUID => CellValue::Uuid(Uuid::from_bytes(self.array()?)),
            tag::DATE => CellValue::Date(self.date()?),
            tag::TIME => CellValue::Time(self.time()?),
            tag::TIMESTAMP => {
                let date = self.date()?;
                CellValue::Timestamp(PrimitiveDateTime::new(date, self.time()?))
            }
            tag::TIMESTAMP_TZ => {
                let date = self.date()?;
                let time = self.time()?;
                let offset = UtcOffset::from_whole_seconds(i32::from_le_bytes(self.array()?))
                    .map_err(|_| CodecError("offset"))?;
                CellValue::TimestampTz(PrimitiveDateTime::new(date, time).assume_offset(offset))
            }
            tag::ARRAY => {
                if depth >= MAX_DEPTH {
                    return Err(CodecError("nesting too deep"));
                }
                let len = self.len()?;
                let mut items = Vec::with_capacity(len.min(self.bytes.len()));
                for _ in 0..len {
                    items.push(self.value(depth + 1)?);
                }
                CellValue::Array(items)
            }
            tag::OTHER => {
                let type_name = self.string()?;
                CellValue::Other {
                    type_name,
                    text: self.string()?,
                }
            }
            _ => return Err(CodecError("unknown tag")),
        })
    }
}

#[cfg(test)]
mod tests {
    use time::macros::{date, datetime, time};

    use super::*;

    fn every_variant() -> ResultRow {
        vec![
            CellValue::Null,
            CellValue::Bool(true),
            CellValue::Bool(false),
            CellValue::Int(i64::MIN),
            CellValue::Float(-0.5),
            CellValue::Float(f64::NAN),
            CellValue::Decimal("12345678901234567890.000001".into()),
            CellValue::Text("héllo 日本 😀".into()),
            CellValue::Bytes(vec![0, 255, 7]),
            CellValue::Json(r#"{"a":[1,2]}"#.into()),
            CellValue::Uuid(Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef)),
            CellValue::Date(date!(1999 - 12 - 31)),
            CellValue::Time(time!(23:59:59.999_999_999)),
            CellValue::Timestamp(datetime!(2026-02-03 04:05:06.7)),
            CellValue::TimestampTz(datetime!(2026-02-03 04:05:06.7 -03:30)),
            CellValue::Array(vec![
                CellValue::Int(1),
                CellValue::Array(vec![CellValue::Null]),
            ]),
            CellValue::Other {
                type_name: "geometry".into(),
                text: "POINT(1 2)".into(),
            },
        ]
    }

    #[test]
    fn round_trips_every_value_variant() {
        let rows = vec![every_variant(), Vec::new(), vec![CellValue::Int(7)]];
        let mut bytes = Vec::new();
        encode_rows(&rows, &mut bytes);
        let back = decode_rows(&bytes).unwrap();
        assert_eq!(back.len(), 3);
        for (a, b) in back[0].iter().zip(&rows[0]) {
            match (a, b) {
                // NaN never equals itself; compare its bits instead.
                (CellValue::Float(x), CellValue::Float(y)) => assert_eq!(x.to_bits(), y.to_bits()),
                _ => assert_eq!(a, b),
            }
        }
        assert_eq!(back[1..], rows[1..]);
    }

    #[test]
    fn rejects_truncated_or_corrupt_input_without_panicking() {
        let mut bytes = Vec::new();
        encode_rows(&[every_variant()], &mut bytes);
        for cut in 0..bytes.len() {
            assert!(decode_rows(&bytes[..cut]).is_err(), "cut at {cut}");
        }
        let mut bad_tag = Vec::new();
        encode_rows(&[vec![CellValue::Null]], &mut bad_tag);
        *bad_tag.last_mut().unwrap() = 200;
        assert!(decode_rows(&bad_tag).is_err());
        bytes.push(0);
        assert!(decode_rows(&bytes).is_err(), "trailing bytes");
    }
}
