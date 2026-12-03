//! Exports finished results without sending row data through the extension host.

use std::borrow::Cow;
use std::io::{self, BufWriter, Write};
use std::path::{Component, Path};

use dbcore_domain::time::format_description::well_known::Rfc3339;
use dbcore_domain::time::{Date, PrimitiveDateTime, Time};
use dbcore_domain::{CellValue, ColumnMeta};
use dbcore_engine::{EngineError, ResultId, ResultStore};
use dbcore_protocol::{ExportFormat, ExportOptions, MAX_SAFE_INTEGER};
use serde::ser::{Serialize, SerializeSeq, Serializer};

const EXPORT_BUF_BYTES: usize = 64 * 1024;

#[cfg(test)]
pub fn write_result(
    store: &ResultStore,
    id: &ResultId,
    format: ExportFormat,
    path: &Path,
) -> Result<u64, EngineError> {
    write_result_with_options(store, id, format, path, None)
}

pub fn write_result_with_options(
    store: &ResultStore,
    id: &ResultId,
    format: ExportFormat,
    path: &Path,
    options: Option<&ExportOptions>,
) -> Result<u64, EngineError> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(EngineError::InvalidRequest(
            "export requires a clean absolute path".into(),
        ));
    }
    if path.is_dir() {
        return Err(EngineError::InvalidRequest(
            "export target must be a file path, not a directory".into(),
        ));
    }
    if !store.fetch_rows(id, 0, 0)?.complete {
        return Err(EngineError::InvalidRequest(
            "wait for the result to finish before exporting".into(),
        ));
    }
    let csv_delim = parse_delimiter(options.and_then(|o| o.csv_delimiter.as_deref()))?;
    let csv_header = options.and_then(|o| o.csv_include_header).unwrap_or(true);
    let csv_quote_all = options.and_then(|o| o.csv_quote_all).unwrap_or(false);
    let json_ndjson = options.and_then(|o| o.json_ndjson).unwrap_or(false);
    let sql_table = options
        .and_then(|o| o.sql_table_name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("result");
    let sql_batch = options
        .and_then(|o| o.sql_batch_size)
        .unwrap_or(1)
        .clamp(1, 1000);

    let columns = store.columns(id)?;
    let names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
    let parent = path
        .parent()
        .ok_or_else(|| EngineError::InvalidRequest("invalid export path".into()))?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
    let mut out = BufWriter::with_capacity(EXPORT_BUF_BYTES, file.as_file_mut());
    let sql_prefix =
        (format == ExportFormat::Sql).then(|| build_sql_insert_prefix(sql_table, &columns));
    match format {
        ExportFormat::Csv => {
            if csv_header {
                csv_str_row(&mut out, names.iter().copied(), csv_delim, csv_quote_all)
                    .map_err(io_error)?;
            }
        }
        ExportFormat::Json if !json_ndjson => {
            out.write_all(b"{\"columns\":")
                .and_then(|()| serde_json::to_writer(&mut out, &names).map_err(io::Error::other))
                .and_then(|()| out.write_all(b",\"rows\":["))
                .map_err(io_error)?;
        }
        ExportFormat::Json => {}
        ExportFormat::Sql => out
            .write_all(
                format!(
                    "-- Exported SQL. Create table \"{}\" with matching columns before importing.\nBEGIN;\n",
                    sql_table.replace('"', "\"\"")
                )
                .as_bytes(),
            )
            .map_err(io_error)?,
    }
    let mut first = true;
    let mut batch_count = 0_u32;
    let rows = store.for_each_chunk(id, |_, rows| {
        for row in rows {
            match format {
                ExportFormat::Csv => csv_value_row(&mut out, row, csv_delim, csv_quote_all),
                ExportFormat::Json if json_ndjson => (|| {
                    serde_json::to_writer(&mut out, &JsonObjectRow(&names, row))
                        .map_err(io::Error::other)?;
                    out.write_all(b"\n")
                })(),
                ExportFormat::Json => (|| {
                    if !first {
                        out.write_all(b",")?;
                    }
                    first = false;
                    serde_json::to_writer(&mut out, &JsonRow(row)).map_err(io::Error::other)
                })(),
                ExportFormat::Sql => {
                    let prefix = sql_prefix
                        .as_deref()
                        .unwrap_or("INSERT INTO \"result\" VALUES ");
                    if batch_count == 0 {
                        out.write_all(prefix.as_bytes()).map_err(io_error)?;
                    } else {
                        out.write_all(b", ").map_err(io_error)?;
                    }
                    sql_value_tuple(&mut out, row).map_err(io_error)?;
                    batch_count += 1;
                    if batch_count >= sql_batch {
                        out.write_all(b";\n").map_err(io_error)?;
                        batch_count = 0;
                    }
                    Ok(())
                }
            }
            .map_err(io_error)?;
        }
        Ok(())
    })?;
    if format == ExportFormat::Sql && batch_count > 0 {
        out.write_all(b";\n").map_err(io_error)?;
    }
    match format {
        ExportFormat::Csv => {}
        ExportFormat::Json if !json_ndjson => out.write_all(b"]}\n").map_err(io_error)?,
        ExportFormat::Json => {}
        ExportFormat::Sql => out.write_all(b"COMMIT;\n").map_err(io_error)?,
    }
    out.flush().map_err(io_error)?;
    drop(out);
    file.persist(path).map_err(|error| io_error(error.error))?;
    Ok(rows)
}

fn parse_delimiter(raw: Option<&str>) -> Result<u8, EngineError> {
    let Some(raw) = raw else {
        return Ok(b',');
    };
    if raw == "\\t" || raw == "\t" {
        return Ok(b'\t');
    }
    let bytes = raw.as_bytes();
    if bytes.len() == 1 && !matches!(bytes[0], b'\r' | b'\n' | b'"') {
        return Ok(bytes[0]);
    }
    Err(EngineError::InvalidRequest(
        "CSV delimiter must be a single character (for example ',', ';', '|', or tab)".into(),
    ))
}

fn io_error(error: io::Error) -> EngineError {
    EngineError::Storage(format!("could not write the export: {error}"))
}

fn build_sql_insert_prefix(table_name: &str, columns: &[ColumnMeta]) -> String {
    let quoted_table = table_name
        .split('.')
        .filter(|part| !part.is_empty())
        .map(|part| format!("\"{}\"", part.trim_matches('"').replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(".");
    let quoted_table = if quoted_table.is_empty() {
        "\"result\"".to_owned()
    } else {
        quoted_table
    };
    if columns.is_empty() {
        return format!("INSERT INTO {quoted_table} VALUES ");
    }
    let mut prefix = format!("INSERT INTO {quoted_table} (");
    for (index, column) in columns.iter().enumerate() {
        if index > 0 {
            prefix.push_str(", ");
        }
        prefix.push('"');
        for ch in column.name.chars() {
            if ch == '"' {
                prefix.push_str("\"\"");
            } else {
                prefix.push(ch);
            }
        }
        prefix.push('"');
    }
    prefix.push_str(") VALUES ");
    prefix
}

fn write_csv_quoted(
    out: &mut impl Write,
    field: &str,
    delimiter: u8,
    quote_all: bool,
) -> io::Result<()> {
    if !quote_all
        && !field
            .bytes()
            .any(|b| b == delimiter || matches!(b, b'"' | b'\r' | b'\n'))
    {
        return out.write_all(field.as_bytes());
    }
    out.write_all(b"\"")?;
    for (index, part) in field.split('"').enumerate() {
        if index > 0 {
            out.write_all(b"\"\"")?;
        }
        out.write_all(part.as_bytes())?;
    }
    out.write_all(b"\"")
}

fn csv_str_row<'a>(
    out: &mut impl Write,
    values: impl Iterator<Item = &'a str>,
    delimiter: u8,
    quote_all: bool,
) -> io::Result<()> {
    for (index, value) in values.enumerate() {
        if index > 0 {
            out.write_all(&[delimiter])?;
        }
        write_csv_quoted(out, value, delimiter, quote_all)?;
    }
    out.write_all(b"\r\n")
}

fn csv_value_row(
    out: &mut impl Write,
    row: &[CellValue],
    delimiter: u8,
    quote_all: bool,
) -> io::Result<()> {
    for (index, value) in row.iter().enumerate() {
        if index > 0 {
            out.write_all(&[delimiter])?;
        }
        let field = text(value);
        write_csv_quoted(out, &field, delimiter, quote_all)?;
    }
    out.write_all(b"\r\n")
}

fn write_sql_string(out: &mut impl Write, text: &str) -> io::Result<()> {
    out.write_all(b"'")?;
    for (index, part) in text.split('\'').enumerate() {
        if index > 0 {
            out.write_all(b"''")?;
        }
        out.write_all(part.as_bytes())?;
    }
    out.write_all(b"'")
}

fn sql_value_tuple(out: &mut impl Write, row: &[CellValue]) -> io::Result<()> {
    out.write_all(b"(")?;
    for (index, value) in row.iter().enumerate() {
        if index > 0 {
            out.write_all(b", ")?;
        }
        match value {
            CellValue::Null => out.write_all(b"NULL")?,
            CellValue::Bool(true) => out.write_all(b"TRUE")?,
            CellValue::Bool(false) => out.write_all(b"FALSE")?,
            CellValue::Int(value) => write!(out, "{value}")?,
            CellValue::Float(value) if value.is_finite() => write!(out, "{value}")?,
            CellValue::Bytes(bytes) => {
                out.write_all(b"X'")?;
                write_hex(out, bytes)?;
                out.write_all(b"'")?;
            }
            _ => {
                let rendered = text(value);
                write_sql_string(out, &rendered)?;
            }
        }
    }
    out.write_all(b")")
}

struct JsonObjectRow<'a>(&'a [&'a str], &'a [CellValue]);

impl Serialize for JsonObjectRow<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, value) in self.0.iter().zip(self.1.iter()) {
            map.serialize_entry(name, &JsonCell(value))?;
        }
        map.end()
    }
}

struct JsonRow<'a>(&'a [CellValue]);

impl Serialize for JsonRow<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for value in self.0 {
            seq.serialize_element(&JsonCell(value))?;
        }
        seq.end()
    }
}

struct JsonCell<'a>(&'a CellValue);

impl Serialize for JsonCell<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            CellValue::Null => serializer.serialize_none(),
            CellValue::Bool(value) => serializer.serialize_bool(*value),
            CellValue::Int(value) if (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(value) => {
                serializer.serialize_i64(*value)
            }
            CellValue::Float(value) if value.is_finite() => serializer.serialize_f64(*value),
            CellValue::Array(values) => JsonRow(values).serialize(serializer),
            other => serializer.serialize_str(&text(other)),
        }
    }
}

fn format_date(date: Date) -> String {
    let (year, month, day) = date.to_calendar_date();
    format!("{year:04}-{:02}-{day:02}", u8::from(month))
}

fn format_time(time: Time) -> String {
    let (hour, minute, second, nanos) = time.as_hms_nano();
    if nanos == 0 {
        format!("{hour:02}:{minute:02}:{second:02}.0")
    } else {
        let mut frac = format!("{nanos:09}");
        while frac.ends_with('0') {
            frac.pop();
        }
        format!("{hour:02}:{minute:02}:{second:02}.{frac}")
    }
}

fn format_timestamp(ts: PrimitiveDateTime) -> String {
    format!("{}T{}", format_date(ts.date()), format_time(ts.time()))
}

fn text(value: &CellValue) -> Cow<'_, str> {
    match value {
        CellValue::Null => Cow::Borrowed(""),
        CellValue::Bool(true) => Cow::Borrowed("true"),
        CellValue::Bool(false) => Cow::Borrowed("false"),
        CellValue::Int(value) => Cow::Owned(value.to_string()),
        CellValue::Float(value) => Cow::Owned(value.to_string()),
        CellValue::Decimal(value) | CellValue::Text(value) | CellValue::Json(value) => {
            Cow::Borrowed(value)
        }
        CellValue::Bytes(value) => Cow::Owned(hex(value)),
        CellValue::Uuid(value) => Cow::Owned(value.hyphenated().to_string()),
        CellValue::Date(value) => Cow::Owned(format_date(*value)),
        CellValue::Time(value) => Cow::Owned(format_time(*value)),
        CellValue::Timestamp(value) => Cow::Owned(format_timestamp(*value)),
        CellValue::TimestampTz(value) => {
            Cow::Owned(value.format(&Rfc3339).unwrap_or_else(|_| value.to_string()))
        }
        CellValue::Array(values) => {
            Cow::Owned(serde_json::to_string(&JsonRow(values)).unwrap_or_else(|_| "[]".into()))
        }
        CellValue::Other(other) => Cow::Borrowed(&other.text),
    }
}

fn write_hex(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut chunk = [0_u8; 512];
    for slice in bytes.chunks(256) {
        for (i, &byte) in slice.iter().enumerate() {
            chunk[i * 2] = DIGITS[usize::from(byte >> 4)];
            chunk[i * 2 + 1] = DIGITS[usize::from(byte & 0x0f)];
        }
        out.write_all(&chunk[..slice.len() * 2])?;
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    text
}

#[cfg(test)]
mod tests {
    use dbcore_domain::time::Month;
    use dbcore_engine::{SessionId, StoreConfig};

    use super::*;

    fn sample_store(root: &Path) -> (ResultStore, ResultId) {
        let store = ResultStore::new(StoreConfig {
            chunk_rows: 2,
            max_memory_bytes: 64,
            spill_root: root.to_owned(),
            ..StoreConfig::default()
        });
        let id = ResultId::generate();
        store.create(
            id.clone(),
            SessionId::generate(),
            vec![
                ColumnMeta::new("id", Some("INT".into())),
                ColumnMeta::new("note", Some("TEXT".into())),
                ColumnMeta::new("flag", Some("BOOL".into())),
                ColumnMeta::new("ts", Some("TIMESTAMP".into())),
                ColumnMeta::new("raw", Some("BLOB".into())),
            ],
        );
        let sample_date = Date::from_calendar_date(2026, Month::January, 2).unwrap();
        let sample_time = Time::from_hms(3, 4, 5).unwrap();
        store
            .append(
                &id,
                vec![
                    vec![
                        CellValue::Int(1),
                        CellValue::Text("a, \"b\"\n'c'".into()),
                        CellValue::Bool(true),
                        CellValue::Timestamp(PrimitiveDateTime::new(sample_date, sample_time)),
                        CellValue::Bytes(vec![0x0a, 0xff]),
                    ],
                    vec![
                        CellValue::Int(MAX_SAFE_INTEGER + 2),
                        CellValue::Null,
                        CellValue::Bool(false),
                        CellValue::Time(sample_time),
                        CellValue::Date(sample_date),
                    ],
                ],
            )
            .unwrap();
        store.finish(&id, false);
        (store, id)
    }

    #[test]
    fn exports_csv_json_and_sql_with_valid_iso_timestamps_and_escaping() {
        let dir = tempfile::tempdir().unwrap();
        let (store, id) = sample_store(dir.path());

        let csv_path = dir.path().join("out.csv");
        assert_eq!(
            write_result(&store, &id, ExportFormat::Csv, &csv_path).unwrap(),
            2
        );
        let csv = std::fs::read_to_string(&csv_path).unwrap();
        assert!(csv.starts_with("id,note,flag,ts,raw\r\n"));
        assert!(csv.contains("\"a, \"\"b\"\"\n'c'\""));
        assert!(csv.contains("2026-01-02T03:04:05.0"));
        assert!(csv.contains("03:04:05.0"));

        let json_path = dir.path().join("out.json");
        assert_eq!(
            write_result(&store, &id, ExportFormat::Json, &json_path).unwrap(),
            2
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
        assert_eq!(parsed["rows"][0][0], 1);
        assert_eq!(parsed["rows"][0][3], "2026-01-02T03:04:05.0");
        assert_eq!(parsed["rows"][1][0], "9007199254740993");
        assert_eq!(parsed["rows"][1][1], serde_json::Value::Null);

        let sql_path = dir.path().join("out.sql");
        assert_eq!(
            write_result(&store, &id, ExportFormat::Sql, &sql_path).unwrap(),
            2
        );
        let sql = std::fs::read_to_string(&sql_path).unwrap();
        assert!(sql.contains("INSERT INTO \"result\" (\"id\", \"note\", \"flag\", \"ts\", \"raw\") VALUES (1, 'a, \"b\"\n''c''', TRUE, '2026-01-02T03:04:05.0', X'0aff');"));
        assert!(sql.contains("FALSE"));
    }

    #[test]
    fn rejects_relative_parent_and_directory_export_paths() {
        let dir = tempfile::tempdir().unwrap();
        let (store, id) = sample_store(dir.path());
        assert!(write_result(&store, &id, ExportFormat::Csv, Path::new("rel.csv")).is_err());
        assert!(
            write_result(
                &store,
                &id,
                ExportFormat::Csv,
                &dir.path().join("../escape.csv")
            )
            .is_err()
        );
        assert!(write_result(&store, &id, ExportFormat::Csv, dir.path()).is_err());
    }

    #[test]
    fn exports_with_custom_csv_ndjson_and_batched_sql_options() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (store, id) = sample_store(dir.path());

        let csv_path = dir.path().join("custom.csv");
        let csv_opts = ExportOptions {
            csv_delimiter: Some(";".into()),
            csv_include_header: Some(false),
            csv_quote_all: Some(true),
            json_ndjson: None,
            sql_table_name: None,
            sql_batch_size: None,
        };
        assert_eq!(
            write_result_with_options(&store, &id, ExportFormat::Csv, &csv_path, Some(&csv_opts))
                .expect("csv"),
            2
        );
        let csv = std::fs::read_to_string(&csv_path).expect("read csv");
        assert!(csv.starts_with("\"1\";"));
        assert!(!csv.contains("id;note;flag"));

        let ndjson_path = dir.path().join("out.ndjson");
        let json_opts = ExportOptions {
            csv_delimiter: None,
            csv_include_header: None,
            csv_quote_all: None,
            json_ndjson: Some(true),
            sql_table_name: None,
            sql_batch_size: None,
        };
        assert_eq!(
            write_result_with_options(
                &store,
                &id,
                ExportFormat::Json,
                &ndjson_path,
                Some(&json_opts)
            )
            .expect("ndjson"),
            2
        );
        let ndjson_text = std::fs::read_to_string(&ndjson_path).expect("read ndjson");
        let lines: Vec<&str> = ndjson_text.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: serde_json::Value = serde_json::from_str(lines[0]).expect("line 1");
        assert_eq!(first["id"], 1);
        assert_eq!(first["flag"], true);

        let sql_path = dir.path().join("batched.sql");
        let sql_opts = ExportOptions {
            csv_delimiter: None,
            csv_include_header: None,
            csv_quote_all: None,
            json_ndjson: None,
            sql_table_name: Some("public.orders".into()),
            sql_batch_size: Some(2),
        };
        assert_eq!(
            write_result_with_options(&store, &id, ExportFormat::Sql, &sql_path, Some(&sql_opts))
                .expect("sql"),
            2
        );
        let sql = std::fs::read_to_string(&sql_path).expect("read sql");
        assert_eq!(sql.matches("INSERT INTO \"public\".\"orders\"").count(), 1);
        assert!(sql.contains("), ("));
    }
}
