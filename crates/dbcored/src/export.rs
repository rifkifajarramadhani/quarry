//! Exports finished results without sending row data through the extension host.

use std::io::{self, BufWriter, Write};
use std::path::Path;

use dbcore_domain::{Value, time::format_description::well_known::Rfc3339};
use dbcore_engine::{EngineError, ResultId, ResultStore};
use dbcore_protocol::{ExportFormat, MAX_SAFE_INTEGER};
use serde_json::{Value as Json, json};

pub fn write_result(
    store: &ResultStore,
    id: &ResultId,
    format: ExportFormat,
    path: &Path,
) -> Result<u64, EngineError> {
    if !path.is_absolute() {
        return Err(EngineError::InvalidRequest(
            "export requires an absolute path".into(),
        ));
    }
    if !store.fetch_rows(id, 0, 0)?.complete {
        return Err(EngineError::InvalidRequest(
            "wait for the result to finish before exporting".into(),
        ));
    }
    let columns = store.columns(id)?;
    let names: Vec<_> = columns.iter().map(|column| column.name.as_str()).collect();
    let parent = path
        .parent()
        .ok_or_else(|| EngineError::InvalidRequest("invalid export path".into()))?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
    let mut out = BufWriter::new(file.as_file_mut());
    match format {
        ExportFormat::Csv => {
            csv_row(&mut out, names.into_iter().map(str::to_owned)).map_err(io_error)?
        }
        ExportFormat::Json => {
            write!(out, "{{\"columns\":{},\"rows\":[", json!(names)).map_err(io_error)?
        }
        ExportFormat::Sql => out
            .write_all(
                b"-- SQLite SQL. Create result with matching columns before importing.\nBEGIN;\n",
            )
            .map_err(io_error)?,
    }
    let mut first = true;
    let rows = store.for_each_chunk(id, |_, rows| {
        for row in rows {
            match format {
                ExportFormat::Csv => csv_row(&mut out, row.iter().map(text)),
                ExportFormat::Json => (|| {
                    if !first {
                        out.write_all(b",")?;
                    }
                    first = false;
                    serde_json::to_writer(
                        &mut out,
                        &row.iter().map(json_value).collect::<Vec<_>>(),
                    )?;
                    Ok(())
                })(),
                ExportFormat::Sql => sql_row(&mut out, row),
            }
            .map_err(io_error)?;
        }
        Ok(())
    })?;
    match format {
        ExportFormat::Csv => {}
        ExportFormat::Json => out.write_all(b"]}\n").map_err(io_error)?,
        ExportFormat::Sql => out.write_all(b"COMMIT;\n").map_err(io_error)?,
    }
    out.flush().map_err(io_error)?;
    drop(out);
    file.persist(path).map_err(|error| io_error(error.error))?;
    Ok(rows)
}

fn io_error(error: io::Error) -> EngineError {
    EngineError::Storage(format!("could not write the export: {error}"))
}

fn csv_row(out: &mut impl Write, values: impl Iterator<Item = String>) -> io::Result<()> {
    for (index, value) in values.enumerate() {
        if index > 0 {
            out.write_all(b",")?;
        }
        if value.contains([',', '"', '\r', '\n']) {
            write!(out, "\"{}\"", value.replace('"', "\"\""))?;
        } else {
            out.write_all(value.as_bytes())?;
        }
    }
    out.write_all(b"\r\n")
}

fn sql_row(out: &mut impl Write, row: &[Value]) -> io::Result<()> {
    out.write_all(b"INSERT INTO \"result\" VALUES (")?;
    for (index, value) in row.iter().enumerate() {
        if index > 0 {
            out.write_all(b", ")?;
        }
        match value {
            Value::Null => out.write_all(b"NULL")?,
            Value::Bool(value) => write!(out, "{}", u8::from(*value))?,
            Value::Int(value) => write!(out, "{value}")?,
            Value::Float(value) if value.is_finite() => write!(out, "{value}")?,
            Value::Bytes(bytes) => write!(out, "X'{}'", hex(bytes))?,
            _ => write!(out, "CAST(X'{}' AS TEXT)", hex(text(value).as_bytes()))?,
        }
    }
    out.write_all(b");\n")
}

fn json_value(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(value) => json!(value),
        Value::Int(value) if (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(value) => json!(value),
        Value::Float(value) if value.is_finite() => json!(value),
        Value::Array(values) => Json::Array(values.iter().map(json_value).collect()),
        _ => json!(text(value)),
    }
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(value) => value.to_string(),
        Value::Int(value) => value.to_string(),
        Value::Float(value) => value.to_string(),
        Value::Decimal(value) | Value::Text(value) | Value::Json(value) => value.clone(),
        Value::Bytes(value) => hex(value),
        Value::Uuid(value) => value.to_string(),
        Value::Date(value) => value.to_string(),
        Value::Time(value) => value.to_string(),
        Value::Timestamp(value) => value.to_string().replace(' ', "T"),
        Value::TimestampTz(value) => value.format(&Rfc3339).unwrap_or_else(|_| value.to_string()),
        Value::Array(values) => Json::Array(values.iter().map(json_value).collect()).to_string(),
        Value::Other { text, .. } => text.clone(),
    }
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
