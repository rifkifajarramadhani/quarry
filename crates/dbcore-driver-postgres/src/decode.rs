//! Maps PostgreSQL values onto the domain [`CellValue`] model.
//!
//! Statements whose columns all have a known binary encoding run on the
//! extended protocol and decode here from binary. Anything else (composite
//! and range types, `money`, PostGIS, ...) runs on the simple protocol and
//! arrives as the server's text, which [`text_value`] maps.

use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use dbcore_domain::CellValue;
use dbcore_domain::time::{Date, Duration, PrimitiveDateTime, Time, UtcOffset};
use dbcore_domain::uuid::Uuid;
use tokio_postgres::types::{Kind, Type};

/// Whether values of `ty` decode from the binary format.
pub(crate) fn is_binary_supported(ty: &Type) -> bool {
    match ty.kind() {
        Kind::Simple => matches!(
            *ty,
            Type::BOOL
                | Type::INT2
                | Type::INT4
                | Type::INT8
                | Type::OID
                | Type::FLOAT4
                | Type::FLOAT8
                | Type::NUMERIC
                | Type::TEXT
                | Type::VARCHAR
                | Type::BPCHAR
                | Type::NAME
                | Type::CHAR
                | Type::UNKNOWN
                | Type::JSON
                | Type::JSONB
                | Type::XML
                | Type::UUID
                | Type::BYTEA
                | Type::DATE
                | Type::TIME
                | Type::TIMETZ
                | Type::TIMESTAMP
                | Type::TIMESTAMPTZ
                | Type::INTERVAL
                | Type::INET
                | Type::CIDR
                | Type::MACADDR
                | Type::MACADDR8
        ),
        // Enum labels travel as text in both formats.
        Kind::Enum(_) => true,
        Kind::Array(element) | Kind::Domain(element) => is_binary_supported(element),
        _ => false,
    }
}

/// Decodes one binary value. A malformed value becomes [`CellValue::Other`] with
/// its hex bytes rather than failing the whole query.
pub(crate) fn binary_value(ty: &Type, raw: Option<&[u8]>) -> CellValue {
    let Some(raw) = raw else {
        return CellValue::Null;
    };
    decode(ty, raw).unwrap_or_else(|| CellValue::other(ty.name(), hex(raw)))
}

fn decode(ty: &Type, raw: &[u8]) -> Option<CellValue> {
    match ty.kind() {
        Kind::Enum(_) => return Some(CellValue::Text(lossy(raw))),
        Kind::Domain(base) => return decode(base, raw),
        Kind::Array(element) => return array(element, raw),
        _ => {}
    }
    Some(match *ty {
        Type::BOOL => CellValue::Bool(*raw.first()? != 0),
        Type::INT2 => CellValue::Int(i64::from(i16::from_be_bytes(raw.try_into().ok()?))),
        Type::INT4 => CellValue::Int(i64::from(i32::from_be_bytes(raw.try_into().ok()?))),
        Type::INT8 => CellValue::Int(i64::from_be_bytes(raw.try_into().ok()?)),
        Type::OID => CellValue::Int(i64::from(u32::from_be_bytes(raw.try_into().ok()?))),
        Type::FLOAT4 => CellValue::Float(f64::from(f32::from_be_bytes(raw.try_into().ok()?))),
        Type::FLOAT8 => CellValue::Float(f64::from_be_bytes(raw.try_into().ok()?)),
        Type::NUMERIC => CellValue::Decimal(numeric(raw)?),
        Type::JSON => CellValue::Json(lossy(raw)),
        // jsonb's binary form is a version byte (1) followed by the text.
        Type::JSONB => match raw.split_first()? {
            (1, text) => CellValue::Json(lossy(text)),
            _ => return None,
        },
        Type::UUID => CellValue::Uuid(Uuid::from_bytes(raw.try_into().ok()?)),
        Type::BYTEA => CellValue::Bytes(raw.to_vec()),
        Type::DATE => date(i32::from_be_bytes(raw.try_into().ok()?)),
        Type::TIME => {
            let micros = i64::from_be_bytes(raw.try_into().ok()?);
            if micros == 86_400_000_000 {
                other(ty, "24:00:00".into())
            } else {
                CellValue::Time(time_of_day(micros)?)
            }
        }
        Type::TIMETZ => {
            let (time, zone) = raw.split_at_checked(8)?;
            let micros = i64::from_be_bytes(time.try_into().ok()?);
            // The zone is stored in seconds west of UTC.
            let west = i32::from_be_bytes(zone.try_into().ok()?);
            let offset = UtcOffset::from_whole_seconds(-west).ok()?;
            let rendered_time = if micros == 86_400_000_000 {
                String::from("24:00:00")
            } else {
                format_time(time_of_day(micros)?)
            };
            other(ty, format!("{rendered_time}{}", format_offset(offset)))
        }
        Type::TIMESTAMP => timestamp(ty, i64::from_be_bytes(raw.try_into().ok()?), false)?,
        Type::TIMESTAMPTZ => timestamp(ty, i64::from_be_bytes(raw.try_into().ok()?), true)?,
        Type::INTERVAL => other(ty, interval(raw)?),
        Type::INET | Type::CIDR => other(ty, inet(raw)?),
        Type::MACADDR | Type::MACADDR8 => {
            let mut mac = String::with_capacity(raw.len() * 3);
            for (index, b) in raw.iter().enumerate() {
                if index > 0 {
                    mac.push(':');
                }
                let _ = write!(mac, "{b:02x}");
            }
            other(ty, mac)
        }
        // text, varchar, bpchar, name, "char", unknown, xml: UTF-8 text.
        _ => CellValue::Text(lossy(raw)),
    })
}

/// Maps a simple-protocol text value. `ty` is `None` when the statement could
/// not be prepared, so its column types are unknown.
pub(crate) fn text_value(ty: Option<&Type>, text: Option<&str>) -> CellValue {
    let Some(text) = text else {
        return CellValue::Null;
    };
    let Some(ty) = ty else {
        return CellValue::Text(text.to_owned());
    };
    let base = match ty.kind() {
        Kind::Domain(base) => base,
        _ => ty,
    };
    let parsed = match *base {
        Type::INT2 | Type::INT4 | Type::INT8 | Type::OID => text.parse().ok().map(CellValue::Int),
        Type::FLOAT4 | Type::FLOAT8 => text.parse().ok().map(CellValue::Float),
        Type::BOOL => match text {
            "t" => Some(CellValue::Bool(true)),
            "f" => Some(CellValue::Bool(false)),
            _ => None,
        },
        Type::NUMERIC => Some(CellValue::Decimal(text.to_owned())),
        Type::JSON | Type::JSONB => Some(CellValue::Json(text.to_owned())),
        Type::UUID => text.parse().ok().map(CellValue::Uuid),
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME => {
            Some(CellValue::Text(text.to_owned()))
        }
        _ => None,
    };
    parsed.unwrap_or_else(|| other(ty, text.to_owned()))
}

fn other(ty: &Type, text: String) -> CellValue {
    CellValue::other(ty.name(), text)
}

fn lossy(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw).into_owned()
}

fn hex(raw: &[u8]) -> String {
    let mut out = String::with_capacity(2 + raw.len() * 2);
    out.push_str("\\x");
    for b in raw {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Days and microseconds count from 2000-01-01 in PostgreSQL.
const PG_EPOCH: Date = match Date::from_ordinal_date(2000, 1) {
    Ok(date) => date,
    Err(_) => panic!("2000-01-01 is a valid date"),
};

fn date(days: i32) -> CellValue {
    match days {
        i32::MAX => special(&Type::DATE, "infinity"),
        i32::MIN => special(&Type::DATE, "-infinity"),
        _ => PG_EPOCH
            .checked_add(Duration::days(i64::from(days)))
            .map_or_else(
                || special(&Type::DATE, &format!("{days} days from 2000-01-01")),
                CellValue::Date,
            ),
    }
}

fn special(ty: &Type, text: &str) -> CellValue {
    other(ty, text.to_owned())
}

fn time_of_day(micros: i64) -> Option<Time> {
    let total = u64::try_from(micros).ok()?;
    let nanos = u32::try_from(total % 1_000_000 * 1000).ok()?;
    let secs = total / 1_000_000;
    let narrow = |v: u64| u8::try_from(v).ok();
    // 24:00:00 is a valid PostgreSQL time but not a valid `Time`.
    Time::from_hms_nano(
        narrow(secs / 3600)?,
        narrow(secs / 60 % 60)?,
        narrow(secs % 60)?,
        nanos,
    )
    .ok()
}

fn timestamp(ty: &Type, micros: i64, utc: bool) -> Option<CellValue> {
    match micros {
        i64::MAX => return Some(special(ty, "infinity")),
        i64::MIN => return Some(special(ty, "-infinity")),
        _ => {}
    }
    let base = PrimitiveDateTime::new(PG_EPOCH, Time::MIDNIGHT);
    let Some(at) = base.checked_add(Duration::microseconds(micros)) else {
        // Beyond year 9999: keep the raw count rather than lose the value.
        return Some(special(ty, &format!("{micros} µs from 2000-01-01")));
    };
    // timestamptz is an instant; binary results carry it in UTC.
    Some(if utc {
        CellValue::TimestampTz(at.assume_utc())
    } else {
        CellValue::Timestamp(at)
    })
}

fn format_time(time: Time) -> String {
    let (h, m, s, nanos) = time.as_hms_nano();
    let mut out = format!("{h:02}:{m:02}:{s:02}");
    if nanos > 0 {
        let micros = format!("{:06}", nanos / 1000);
        let _ = write!(out, ".{}", micros.trim_end_matches('0'));
    }
    out
}

fn format_offset(offset: UtcOffset) -> String {
    let (h, m, s) = offset.as_hms();
    let sign = if offset.is_negative() { '-' } else { '+' };
    let mut out = format!("{sign}{:02}", h.unsigned_abs());
    if m != 0 || s != 0 {
        let _ = write!(out, ":{:02}", m.unsigned_abs());
    }
    if s != 0 {
        let _ = write!(out, ":{:02}", s.unsigned_abs());
    }
    out
}

/// Formats an interval like PostgreSQL's default `IntervalStyle`, for
/// example `1 year 2 mons 3 days 04:05:06.5`.
fn interval(raw: &[u8]) -> Option<String> {
    let (micros, rest) = raw.split_at_checked(8)?;
    let (days, months) = rest.split_at_checked(4)?;
    let micros = i64::from_be_bytes(micros.try_into().ok()?);
    let days = i32::from_be_bytes(days.try_into().ok()?);
    let months = i32::from_be_bytes(months.try_into().ok()?);

    // PostgreSQL writes "1 day" but "-1 days".
    let plural = |n: i32, unit: &str| {
        if n == 1 {
            format!("{n} {unit}")
        } else {
            format!("{n} {unit}s")
        }
    };
    let mut parts = Vec::new();
    let (years, months) = (months / 12, months % 12);
    if years != 0 {
        parts.push(plural(years, "year"));
    }
    if months != 0 {
        parts.push(plural(months, "mon"));
    }
    if days != 0 {
        parts.push(plural(days, "day"));
    }
    if micros != 0 || parts.is_empty() {
        let sign = if micros < 0 { "-" } else { "" };
        let abs = micros.unsigned_abs();
        let secs = abs / 1_000_000;
        let mut time = format!(
            "{sign}{:02}:{:02}:{:02}",
            secs / 3600,
            secs / 60 % 60,
            secs % 60
        );
        if abs % 1_000_000 != 0 {
            let frac = format!("{:06}", abs % 1_000_000);
            let _ = write!(time, ".{}", frac.trim_end_matches('0'));
        }
        parts.push(time);
    }
    Some(parts.join(" "))
}

/// Formats `inet`/`cidr`: family, prefix bits, is-cidr flag, address length,
/// then the address bytes.
fn inet(raw: &[u8]) -> Option<String> {
    let [family, bits, is_cidr, len, address @ ..] = raw else {
        return None;
    };
    if usize::from(*len) != address.len() {
        return None;
    }
    let (ip, max_bits) = match family {
        2 => (
            IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(address).ok()?)),
            32,
        ),
        3 => (
            IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(address).ok()?)),
            128,
        ),
        _ => return None,
    };
    Some(if *is_cidr != 0 || *bits != max_bits {
        format!("{ip}/{bits}")
    } else {
        ip.to_string()
    })
}

/// Formats a binary `numeric` exactly: base-10000 digits with a weight (the
/// power of the first digit group), a sign, and a display scale.
fn numeric(raw: &[u8]) -> Option<String> {
    let header = |i: usize| raw.get(i..i + 2).map(|b| u16::from_be_bytes([b[0], b[1]]));
    let ndigits = usize::from(header(0)?);
    let weight = i32::from(header(2)?.cast_signed());
    let sign = header(4)?;
    let dscale = usize::from(header(6)?);
    let digits: Vec<u16> = (0..ndigits)
        .map(|i| header(8 + i * 2))
        .collect::<Option<_>>()?;
    match sign {
        0xC000 => return Some("NaN".into()),
        0xD000 => return Some("Infinity".into()),
        0xF000 => return Some("-Infinity".into()),
        0x0000 | 0x4000 => {}
        _ => return None,
    }
    let group = |index: i32| -> u16 {
        usize::try_from(index)
            .ok()
            .and_then(|i| digits.get(i).copied())
            .unwrap_or(0)
    };

    let mut out = String::new();
    if sign == 0x4000 {
        out.push('-');
    }
    if weight < 0 {
        out.push('0');
    } else {
        for index in 0..=weight {
            if index == 0 {
                let _ = write!(out, "{}", group(index));
            } else {
                let _ = write!(out, "{:04}", group(index));
            }
        }
    }
    if dscale > 0 {
        let mut fraction = String::with_capacity(dscale + 4);
        let mut index = weight + 1;
        while fraction.len() < dscale {
            let _ = write!(fraction, "{:04}", group(index));
            index += 1;
        }
        fraction.truncate(dscale);
        out.push('.');
        out.push_str(&fraction);
    }
    Some(out)
}

/// Decodes a binary array into nested [`CellValue::Array`]s, one level per
/// dimension. Lower bounds other than 1 are not represented.
fn array(element: &Type, raw: &[u8]) -> Option<CellValue> {
    let mut reader = Reader(raw);
    let ndim = usize::try_from(reader.i32()?).ok()?;
    let _has_nulls = reader.i32()?;
    let _element_oid = reader.i32()?;
    if ndim == 0 {
        return Some(CellValue::Array(Vec::new()));
    }
    let mut dims = Vec::with_capacity(ndim.min(6));
    for _ in 0..ndim {
        dims.push(usize::try_from(reader.i32()?).ok()?);
        let _lower_bound = reader.i32()?;
    }
    let total = dims
        .iter()
        .try_fold(1_usize, |acc, d| acc.checked_mul(*d))?;
    let mut flat = Vec::with_capacity(total.min(raw.len()));
    for _ in 0..total {
        let len = reader.i32()?;
        flat.push(if len < 0 {
            CellValue::Null
        } else {
            binary_value(element, Some(reader.take(usize::try_from(len).ok()?)?))
        });
    }
    Some(nest(&dims, &mut flat.into_iter()))
}

fn nest(dims: &[usize], items: &mut impl Iterator<Item = CellValue>) -> CellValue {
    match dims {
        [] | [_] => CellValue::Array(items.take(dims.first().copied().unwrap_or(0)).collect()),
        [outer, inner @ ..] => CellValue::Array((0..*outer).map(|_| nest(inner, items)).collect()),
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n)?;
        self.0 = tail;
        Some(head)
    }

    fn i32(&mut self) -> Option<i32> {
        Some(i32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numeric_bytes(weight: i16, sign: u16, dscale: u16, digits: &[u16]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&u16::try_from(digits.len()).unwrap().to_be_bytes());
        out.extend_from_slice(&weight.to_be_bytes());
        out.extend_from_slice(&sign.to_be_bytes());
        out.extend_from_slice(&dscale.to_be_bytes());
        for d in digits {
            out.extend_from_slice(&d.to_be_bytes());
        }
        out
    }

    #[test]
    fn formats_numeric_exactly() {
        // 12345678901234567890.0001 = [1234, 5678, 9012, 3456, 7890] . [0001]
        let n = numeric_bytes(4, 0, 4, &[1234, 5678, 9012, 3456, 7890, 1]);
        assert_eq!(numeric(&n).unwrap(), "12345678901234567890.0001");
        assert_eq!(
            numeric(&numeric_bytes(0, 0x4000, 2, &[12, 3400])).unwrap(),
            "-12.34"
        );
        // 0.000012 is the base-10000 group 1200 at weight -2.
        assert_eq!(
            numeric(&numeric_bytes(-2, 0, 6, &[1200])).unwrap(),
            "0.000012"
        );
        assert_eq!(numeric(&numeric_bytes(0, 0, 0, &[])).unwrap(), "0");
        assert_eq!(numeric(&numeric_bytes(1, 0, 0, &[1])).unwrap(), "10000");
        assert_eq!(numeric(&numeric_bytes(0, 0xC000, 0, &[])).unwrap(), "NaN");
        assert_eq!(
            numeric(&numeric_bytes(0, 0xF000, 0, &[])).unwrap(),
            "-Infinity"
        );
        assert!(numeric(&[0, 1]).is_none());
    }

    #[test]
    fn formats_intervals_like_postgres() {
        let iv = |micros: i64, days: i32, months: i32| {
            let mut raw = micros.to_be_bytes().to_vec();
            raw.extend_from_slice(&days.to_be_bytes());
            raw.extend_from_slice(&months.to_be_bytes());
            interval(&raw).unwrap()
        };
        assert_eq!(iv(0, 0, 0), "00:00:00");
        assert_eq!(iv(14_706_500_000, 3, 14), "1 year 2 mons 3 days 04:05:06.5");
        assert_eq!(iv(-1_000_000, -1, 0), "-1 days -00:00:01");
    }

    #[test]
    fn decodes_temporal_values() {
        assert_eq!(
            binary_value(&Type::DATE, Some(&0_i32.to_be_bytes())),
            CellValue::Date(PG_EPOCH)
        );
        assert!(matches!(
            binary_value(&Type::TIMESTAMPTZ, Some(&i64::MAX.to_be_bytes())),
            CellValue::Other(ref other) if other.text == "infinity"
        ));
        let one_day = 86_400_000_000_i64;
        let CellValue::Timestamp(ts) = binary_value(&Type::TIMESTAMP, Some(&one_day.to_be_bytes()))
        else {
            panic!("expected a timestamp");
        };
        assert_eq!(ts.date(), Date::from_ordinal_date(2000, 2).unwrap());
        let mut timetz = 3_600_000_000_i64.to_be_bytes().to_vec();
        timetz.extend_from_slice(&(-25_200_i32).to_be_bytes());
        assert_eq!(
            binary_value(&Type::TIMETZ, Some(&timetz)),
            CellValue::other("timetz", "01:00:00+07")
        );
    }

    #[test]
    fn decodes_network_values_and_arrays() {
        assert_eq!(inet(&[2, 32, 0, 4, 10, 0, 0, 1]).unwrap(), "10.0.0.1");
        assert_eq!(inet(&[2, 24, 1, 4, 10, 0, 0, 0]).unwrap(), "10.0.0.0/24");
        assert!(inet(&[2, 32, 0, 5, 1, 2, 3, 4]).is_none());

        // int4[2][2] = {{1,NULL},{3,4}}
        let mut raw = Vec::new();
        for v in [2_i32, 1, 23, 2, 1, 2, 1] {
            raw.extend_from_slice(&v.to_be_bytes());
        }
        for cell in [Some(1_i32), None, Some(3), Some(4)] {
            match cell {
                Some(v) => {
                    raw.extend_from_slice(&4_i32.to_be_bytes());
                    raw.extend_from_slice(&v.to_be_bytes());
                }
                None => raw.extend_from_slice(&(-1_i32).to_be_bytes()),
            }
        }
        assert_eq!(
            binary_value(&Type::INT4_ARRAY, Some(&raw)),
            CellValue::Array(vec![
                CellValue::Array(vec![CellValue::Int(1), CellValue::Null]),
                CellValue::Array(vec![CellValue::Int(3), CellValue::Int(4)]),
            ])
        );
    }

    #[test]
    fn malformed_values_fall_back_to_hex() {
        assert_eq!(
            binary_value(&Type::INT4, Some(&[1, 2])),
            CellValue::other("int4", "\\x0102")
        );
        assert_eq!(binary_value(&Type::INT4, None), CellValue::Null);
    }

    #[test]
    fn maps_text_values_by_type() {
        assert_eq!(
            text_value(Some(&Type::INT8), Some("42")),
            CellValue::Int(42)
        );
        assert_eq!(
            text_value(Some(&Type::BOOL), Some("t")),
            CellValue::Bool(true)
        );
        assert_eq!(
            text_value(Some(&Type::MONEY), Some("$1.00")),
            CellValue::other("money", "$1.00")
        );
        assert_eq!(text_value(None, Some("x")), CellValue::Text("x".into()));
        assert_eq!(text_value(Some(&Type::TEXT), None), CellValue::Null);
    }
}
