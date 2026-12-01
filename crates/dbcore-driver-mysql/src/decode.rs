use dbcore_domain::CellValue;
use mysql_async::{Column, Value as MysqlValue, consts::ColumnType};
use time::{Date, Month, Time};

pub(super) fn type_name(column: &Column) -> String {
    format!("{:?}", column.column_type())
        .trim_start_matches("MYSQL_TYPE_")
        .to_owned()
}

pub(super) fn decode(value: MysqlValue, column: &Column) -> CellValue {
    use ColumnType::*;
    match value {
        MysqlValue::NULL => CellValue::Null,
        MysqlValue::Int(value) => CellValue::Int(value),
        MysqlValue::UInt(value) => i64::try_from(value)
            .map_or_else(|_| CellValue::Decimal(value.to_string()), CellValue::Int),
        MysqlValue::Float(value) => CellValue::Float(f64::from(value)),
        MysqlValue::Double(value) => CellValue::Float(value),
        MysqlValue::Bytes(bytes) => match column.column_type() {
            MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => {
                CellValue::Decimal(String::from_utf8_lossy(&bytes).into_owned())
            }
            MYSQL_TYPE_JSON => CellValue::Json(String::from_utf8_lossy(&bytes).into_owned()),
            MYSQL_TYPE_BIT | MYSQL_TYPE_GEOMETRY => CellValue::Bytes(bytes),
            _ if column.character_set() == 63 => CellValue::Bytes(bytes),
            _ => match String::from_utf8(bytes) {
                Ok(text) => CellValue::Text(text),
                Err(error) => CellValue::Bytes(error.into_bytes()),
            },
        },
        MysqlValue::Date(y, m, d, h, min, s, micros) => {
            let date = Month::try_from(m)
                .ok()
                .and_then(|month| Date::from_calendar_date(i32::from(y), month, d).ok());
            let date_only = matches!(column.column_type(), MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE);
            if let Some(date) = date {
                if date_only {
                    return CellValue::Date(date);
                }
                if let Ok(time) = Time::from_hms_micro(h, min, s, micros) {
                    return CellValue::Timestamp(date.with_time(time));
                }
            }
            let mut text = format!("{y:04}-{m:02}-{d:02}");
            if !date_only {
                text.push_str(&format!(" {h:02}:{min:02}:{s:02}.{micros:06}"));
            }
            CellValue::Other {
                type_name: type_name(column),
                text,
            }
        }
        MysqlValue::Time(negative, days, h, m, s, micros) => {
            if !negative
                && days == 0
                && let Ok(time) = Time::from_hms_micro(h, m, s, micros)
            {
                return CellValue::Time(time);
            }
            let sign = if negative { "-" } else { "" };
            let hours = u64::from(days) * 24 + u64::from(h);
            CellValue::Other {
                type_name: type_name(column),
                text: format!("{sign}{hours:02}:{m:02}:{s:02}.{micros:06}"),
            }
        }
    }
}
