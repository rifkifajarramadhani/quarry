//! Streaming CSV and JSON data preview and batched transactional import.
//!
//! Reads files record-by-record from a `BufReader` so large files never load
//! fully into memory, batches inserts through `SessionManager::execute_dml_batch`,
//! and honors cancellation between batches.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Component, Path};
use std::sync::Arc;

use dbcore_domain::{CellValue, ParameterizedStatement};
use dbcore_engine::{SessionId, SessionManager};
use dbcore_protocol::{
    ErrorCode, ImportColumnMapping, ImportDataParams, ImportFormat, JobEvent, JobKind,
    PreviewImportParams, PreviewImportResult, QueryError,
};
use dbcore_sql::{Dialect, quote_ident, quote_relation_path};
use serde_json::{Value as JsonValue, value::RawValue};

use crate::jobs::{ActiveJob, ProgressThrottle};
use crate::rpc::RpcError;

const DEFAULT_PREVIEW_ROWS: usize = 20;
const MAX_PREVIEW_ROWS: usize = 100;
const DEFAULT_BATCH_SIZE: usize = 500;
const MAX_BATCH_SIZE: usize = 2_000;
/// Cap a single CSV or JSON record to protect against malformed unbounded files.
const MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;

/// Streams the first N records from a CSV or JSON file for import mapping preview.
pub fn preview_import(params: &PreviewImportParams) -> Result<PreviewImportResult, RpcError> {
    let path = Path::new(&params.source_path);
    validate_clean_file_path(path)?;
    let max_rows = usize::try_from(params.max_rows.unwrap_or(DEFAULT_PREVIEW_ROWS as u32))
        .unwrap_or(DEFAULT_PREVIEW_ROWS)
        .clamp(1, MAX_PREVIEW_ROWS);

    match params.format {
        ImportFormat::Csv => {
            let delimiter = parse_delimiter(params.delimiter.as_deref())?;
            let has_header = params.has_header.unwrap_or(true);
            preview_csv(path, delimiter, has_header, max_rows)
        }
        ImportFormat::Json => preview_json(path, max_rows),
    }
}

/// Runs a streaming import job, emitting `Started`, throttled `Progress`, and
/// terminal `Finished` / `Cancelled` / `Failed` events.
pub async fn run_import_job<F>(
    engine: Arc<SessionManager>,
    params: ImportDataParams,
    active_job: ActiveJob,
    emit: F,
) where
    F: Fn(JobEvent) + Send + Sync + 'static,
{
    emit(JobEvent::Started {
        job_kind: JobKind::Import,
        message: Some(format!("Starting {} import", format_label(params.format))),
    });

    match execute_import(&engine, &params, &active_job, &emit).await {
        Ok(rows_processed) => {
            emit(JobEvent::Finished {
                rows_processed: Some(rows_processed),
                bytes_written: None,
                target_path: None,
                message: Some(format!("Imported {rows_processed} rows")),
            });
        }
        Err(ImportFailure::Cancelled(rows_so_far)) => {
            emit(JobEvent::Cancelled {
                message: Some(format!(
                    "Import cancelled after {rows_so_far} committed rows"
                )),
            });
        }
        Err(ImportFailure::Error(error)) => {
            emit(JobEvent::Failed { error });
        }
    }
}

enum ImportFailure {
    Cancelled(u64),
    Error(QueryError),
}

async fn execute_import<F>(
    engine: &Arc<SessionManager>,
    params: &ImportDataParams,
    active_job: &ActiveJob,
    emit: &F,
) -> Result<u64, ImportFailure>
where
    F: Fn(JobEvent),
{
    let source_path = Path::new(&params.source_path);
    validate_clean_file_path(source_path)
        .map_err(|err| ImportFailure::Error(rpc_to_query_err(err)))?;
    if params.mapping.is_empty() {
        return Err(ImportFailure::Error(invalid_query_err(
            "import requires at least one column mapping",
        )));
    }

    let mut seen_targets = HashSet::new();
    for map in &params.mapping {
        if map.source_column.is_empty() || map.target_column.is_empty() {
            return Err(ImportFailure::Error(invalid_query_err(
                "import column mappings cannot have empty source or target column names",
            )));
        }
        if !seen_targets.insert(map.target_column.as_str()) {
            return Err(ImportFailure::Error(invalid_query_err(format!(
                "duplicate target column '{}' in import mapping",
                map.target_column
            ))));
        }
    }

    let session_id = SessionId::from(params.session_id.clone());
    let dialect = engine
        .session_dialect(&session_id)
        .map_err(|err| ImportFailure::Error(engine_to_query_err(err)))?;
    let desc = engine
        .describe_table(&session_id, params.path.clone())
        .await
        .map_err(|err| ImportFailure::Error(engine_to_query_err(err)))?;
    if desc.is_view {
        return Err(ImportFailure::Error(invalid_query_err(
            "views are read-only and cannot be imported into",
        )));
    }

    let col_meta: HashMap<String, (String, bool)> = desc
        .columns
        .into_iter()
        .map(|c| (c.name, (c.data_type, c.nullable)))
        .collect();
    for map in &params.mapping {
        if !col_meta.contains_key(&map.target_column) {
            return Err(ImportFailure::Error(invalid_query_err(format!(
                "target column '{}' does not exist on table",
                map.target_column
            ))));
        }
    }

    let target_table = quote_relation_path(&params.path, dialect)
        .map_err(|msg| ImportFailure::Error(invalid_query_err(msg)))?;
    let insert_sql = build_insert_template(&target_table, &params.mapping, &col_meta, dialect);

    let options = params.options.clone().unwrap_or_default();
    let batch_size = usize::try_from(options.batch_size.unwrap_or(DEFAULT_BATCH_SIZE as u32))
        .unwrap_or(DEFAULT_BATCH_SIZE)
        .clamp(1, MAX_BATCH_SIZE);

    let mut stream = RecordStream::open(
        source_path,
        params.format,
        options.delimiter.as_deref(),
        options.has_header.unwrap_or(true),
    )
    .map_err(|err| ImportFailure::Error(rpc_to_query_err(err)))?;

    let mut throttle = ProgressThrottle::default();
    let mut rows_committed: u64 = 0;
    let mut row_number: u64 = 0;

    loop {
        if active_job.is_cancelled() {
            return Err(ImportFailure::Cancelled(rows_committed));
        }

        let batch_start_row = row_number + 1;
        let mut batch_statements: Vec<ParameterizedStatement> = Vec::with_capacity(batch_size);

        for _ in 0..batch_size {
            if active_job.is_cancelled() {
                return Err(ImportFailure::Cancelled(rows_committed));
            }
            match stream.next_record() {
                Ok(Some(record)) => {
                    row_number += 1;
                    let cell_params = build_row_params(&record, &params.mapping, &col_meta)
                        .map_err(|msg| {
                            ImportFailure::Error(invalid_query_err(format!(
                                "row {row_number}: {msg}"
                            )))
                        })?;
                    batch_statements.push(ParameterizedStatement {
                        sql: insert_sql.clone(),
                        params: cell_params,
                        expected_rows: Some(1),
                    });
                }
                Ok(None) => break,
                Err(msg) => {
                    return Err(ImportFailure::Error(invalid_query_err(format!(
                        "row {}: {msg}",
                        row_number + 1
                    ))));
                }
            }
        }

        if batch_statements.is_empty() {
            break;
        }

        let batch_len = u64::try_from(batch_statements.len()).unwrap_or(0);
        let batch_end_row = batch_start_row + batch_len - 1;

        if let Err(err) = engine
            .execute_dml_batch(&session_id, batch_statements)
            .await
        {
            let mut qe = engine_to_query_err(err);
            qe.message = format!(
                "import failed on rows {batch_start_row}..={batch_end_row} (batch rolled back after {rows_committed} committed rows): {}",
                qe.message
            );
            return Err(ImportFailure::Error(qe));
        }

        rows_committed += batch_len;
        if throttle.should_emit(false) {
            emit(JobEvent::Progress {
                completed: rows_committed,
                total: None,
                unit: "rows".into(),
                message: Some(format!("Imported {rows_committed} rows…")),
            });
        }
    }

    Ok(rows_committed)
}

fn build_insert_template(
    quoted_table: &str,
    mapping: &[ImportColumnMapping],
    col_meta: &HashMap<String, (String, bool)>,
    dialect: Dialect,
) -> String {
    let cols = mapping
        .iter()
        .map(|m| quote_ident(&m.target_column, dialect))
        .collect::<Vec<_>>()
        .join(", ");
    let placeholders = mapping
        .iter()
        .enumerate()
        .map(|(idx, m)| match dialect {
            Dialect::Postgres => {
                let param_idx = idx + 1;
                if let Some((data_type, _)) = col_meta.get(&m.target_column) {
                    pg_cast_placeholder(param_idx, data_type)
                } else {
                    format!("${param_idx}")
                }
            }
            Dialect::Sqlite | Dialect::Mysql => "?".into(),
            Dialect::Mssql => format!("@p{}", idx + 1),
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("INSERT INTO {quoted_table} ({cols}) VALUES ({placeholders})")
}

/// Generates a typed PostgreSQL placeholder matching `dbcore-sql/src/dml.rs`.
fn pg_cast_placeholder(idx: usize, data_type: &str) -> String {
    let trimmed = data_type.trim();
    if trimmed.is_empty() {
        return format!("${idx}");
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "bytea" || lower == "text" || lower.starts_with("character") || lower == "varchar" {
        return format!("${idx}");
    }
    // Safe cast for Postgres data types (numeric, bigint, uuid, jsonb, timestamptz, etc.)
    if trimmed.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b' ' | b'(' | b')' | b',' | b'[' | b']')
    }) {
        format!("CAST(${idx}::text AS {trimmed})")
    } else {
        format!("${idx}")
    }
}

enum SourceRecord {
    Csv {
        headers: Vec<String>,
        fields: Vec<String>,
    },
    Json(JsonRecord),
}

fn build_row_params(
    record: &SourceRecord,
    mapping: &[ImportColumnMapping],
    col_meta: &HashMap<String, (String, bool)>,
) -> Result<Vec<CellValue>, String> {
    let mut out = Vec::with_capacity(mapping.len());
    match record {
        SourceRecord::Csv { headers, fields } => {
            for map in mapping {
                let Some(idx) = headers.iter().position(|h| h == &map.source_column) else {
                    return Err(format!(
                        "source column '{}' not found in CSV headers",
                        map.source_column
                    ));
                };
                let raw = fields.get(idx).map(String::as_str);
                let (data_type, nullable) = col_meta
                    .get(&map.target_column)
                    .map_or(("", true), |(t, n)| (t.as_str(), *n));
                out.push(csv_cell_to_value(raw, data_type, nullable));
            }
        }
        SourceRecord::Json(obj) => {
            for map in mapping {
                let value = obj.get(&map.source_column);
                let (data_type, _nullable) = col_meta
                    .get(&map.target_column)
                    .map_or(("", true), |(t, n)| (t.as_str(), *n));
                out.push(json_cell_to_value(value, data_type));
            }
        }
    }
    Ok(out)
}

fn csv_cell_to_value(raw: Option<&str>, data_type: &str, nullable: bool) -> CellValue {
    let Some(s) = raw else {
        return CellValue::Null;
    };
    if s == "\\N" {
        return CellValue::Null;
    }
    let lower = data_type.trim().to_ascii_lowercase();
    if s.is_empty() && nullable && !is_textual_type(&lower) {
        return CellValue::Null;
    }
    if is_bool_type(&lower) {
        match s.trim().to_ascii_lowercase().as_str() {
            "true" | "t" | "1" | "yes" => return CellValue::Bool(true),
            "false" | "f" | "0" | "no" => return CellValue::Bool(false),
            _ => {}
        }
    }
    if is_integer_type(&lower)
        && let Ok(i) = s.trim().parse::<i64>()
    {
        return CellValue::Int(i);
    }
    if is_float_type(&lower)
        && let Ok(f) = s.trim().parse::<f64>()
        && f.is_finite()
    {
        return CellValue::Float(f);
    }
    if is_decimal_type(&lower) {
        return CellValue::Decimal(s.trim().to_owned());
    }
    if is_json_type(&lower) {
        return CellValue::Json(s.to_owned());
    }
    CellValue::Text(s.to_owned())
}

/// One JSON object from an import file. Numbers keep their exact source
/// text so decimals and integers beyond `f64` precision survive the import.
type JsonRecord = BTreeMap<String, JsonField>;

#[derive(Debug, Clone, PartialEq)]
enum JsonField {
    Number(String),
    Value(JsonValue),
}

fn parse_json_record(raw: &str) -> Result<JsonRecord, String> {
    let fields: BTreeMap<String, Box<RawValue>> =
        serde_json::from_str(raw).map_err(|err| format!("invalid JSON object: {err}"))?;
    fields
        .into_iter()
        .map(|(key, value)| {
            let text = value.get();
            let field = if text.starts_with(|c: char| c == '-' || c.is_ascii_digit()) {
                JsonField::Number(text.to_owned())
            } else {
                JsonField::Value(
                    serde_json::from_str(text)
                        .map_err(|err| format!("invalid JSON value: {err}"))?,
                )
            };
            Ok((key, field))
        })
        .collect()
}

fn json_cell_to_value(value: Option<&JsonField>, data_type: &str) -> CellValue {
    let lower = data_type.trim().to_ascii_lowercase();
    let val = match value {
        None => return CellValue::Null,
        Some(JsonField::Number(text)) => {
            return if is_decimal_type(&lower) {
                CellValue::Decimal(text.clone())
            } else if let Ok(i) = text.parse::<i64>() {
                CellValue::Int(i)
            } else if is_float_type(&lower)
                && let Ok(f) = text.parse::<f64>()
                && f.is_finite()
            {
                CellValue::Float(f)
            } else {
                // Exact text; the database parses it for the target type.
                CellValue::Decimal(text.clone())
            };
        }
        Some(JsonField::Value(val)) => val,
    };
    match val {
        JsonValue::Null => CellValue::Null,
        JsonValue::Bool(b) => CellValue::Bool(*b),
        JsonValue::Number(n) => CellValue::Decimal(n.to_string()),
        JsonValue::String(s) => {
            if is_json_type(&lower) {
                CellValue::Json(s.clone())
            } else {
                CellValue::Text(s.clone())
            }
        }
        JsonValue::Array(_) | JsonValue::Object(_) => {
            CellValue::Json(serde_json::to_string(val).unwrap_or_default())
        }
    }
}

fn is_textual_type(lower: &str) -> bool {
    lower.is_empty()
        || lower.contains("char")
        || lower.contains("text")
        || lower.contains("clob")
        || lower == "string"
}

fn is_bool_type(lower: &str) -> bool {
    // MySQL and MariaDB report `BOOLEAN` columns as `tinyint(1)`.
    lower == "bool" || lower == "boolean" || lower.starts_with("tinyint(1)")
}

fn is_integer_type(lower: &str) -> bool {
    lower.contains("int") && !lower.contains("point") && !lower.contains("interval")
}

fn is_float_type(lower: &str) -> bool {
    lower.contains("float") || lower.contains("double") || lower == "real"
}

fn is_decimal_type(lower: &str) -> bool {
    lower.contains("numeric") || lower.contains("decimal")
}

fn is_json_type(lower: &str) -> bool {
    lower == "json" || lower == "jsonb"
}

enum RecordStream {
    Csv {
        reader: CsvStreamReader<BufReader<File>>,
        headers: Vec<String>,
        first_data_row: Option<Vec<String>>,
    },
    Json(JsonObjectStream<BufReader<File>>),
}

impl RecordStream {
    fn open(
        path: &Path,
        format: ImportFormat,
        delimiter: Option<&str>,
        has_header: bool,
    ) -> Result<Self, RpcError> {
        let file = File::open(path)
            .map_err(|err| RpcError::invalid_params(format!("cannot open import file: {err}")))?;
        let reader = BufReader::new(file);
        match format {
            ImportFormat::Csv => {
                let delim = parse_delimiter(delimiter)?;
                let mut csv = CsvStreamReader::new(reader, delim);
                let first = csv
                    .next_record()
                    .map_err(|msg| RpcError::invalid_params(format!("invalid CSV: {msg}")))?;
                let Some(mut first_row) = first else {
                    return Ok(Self::Csv {
                        reader: csv,
                        headers: Vec::new(),
                        first_data_row: None,
                    });
                };
                // Strip UTF-8 BOM on the first field if present.
                if let Some(first_cell) = first_row.first_mut()
                    && let Some(stripped) = first_cell.strip_prefix('\u{feff}')
                {
                    *first_cell = stripped.to_owned();
                }
                if has_header {
                    Ok(Self::Csv {
                        reader: csv,
                        headers: first_row,
                        first_data_row: None,
                    })
                } else {
                    let headers = (1..=first_row.len())
                        .map(|idx| format!("col_{idx}"))
                        .collect();
                    Ok(Self::Csv {
                        reader: csv,
                        headers,
                        first_data_row: Some(first_row),
                    })
                }
            }
            ImportFormat::Json => {
                let stream = JsonObjectStream::new(reader)
                    .map_err(|msg| RpcError::invalid_params(format!("invalid JSON: {msg}")))?;
                Ok(Self::Json(stream))
            }
        }
    }

    fn next_record(&mut self) -> Result<Option<SourceRecord>, String> {
        match self {
            Self::Csv {
                reader,
                headers,
                first_data_row,
            } => {
                if let Some(row) = first_data_row.take() {
                    return Ok(Some(SourceRecord::Csv {
                        headers: headers.clone(),
                        fields: row,
                    }));
                }
                match reader.next_record()? {
                    Some(fields) => Ok(Some(SourceRecord::Csv {
                        headers: headers.clone(),
                        fields,
                    })),
                    None => Ok(None),
                }
            }
            Self::Json(stream) => stream.next_object().map(|opt| opt.map(SourceRecord::Json)),
        }
    }
}

fn preview_csv(
    path: &Path,
    delimiter: u8,
    has_header: bool,
    max_rows: usize,
) -> Result<PreviewImportResult, RpcError> {
    let delim_str = String::from(char::from(delimiter));
    let mut stream = RecordStream::open(path, ImportFormat::Csv, Some(&delim_str), has_header)?;
    let headers = match &stream {
        RecordStream::Csv { headers, .. } => headers.clone(),
        RecordStream::Json(_) => Vec::new(),
    };
    let mut rows = Vec::with_capacity(max_rows);
    while rows.len() < max_rows {
        match stream
            .next_record()
            .map_err(|msg| RpcError::invalid_params(format!("invalid CSV: {msg}")))?
        {
            Some(SourceRecord::Csv { fields, .. }) => {
                let row = (0..headers.len())
                    .map(|idx| fields.get(idx).cloned())
                    .collect();
                rows.push(row);
            }
            Some(SourceRecord::Json(_)) | None => break,
        }
    }
    Ok(PreviewImportResult { headers, rows })
}

fn preview_json(path: &Path, max_rows: usize) -> Result<PreviewImportResult, RpcError> {
    let mut stream = RecordStream::open(path, ImportFormat::Json, None, true)?;
    let mut objects: Vec<JsonRecord> = Vec::with_capacity(max_rows);
    let mut headers: Vec<String> = Vec::new();
    let mut seen_headers: HashSet<String> = HashSet::new();

    while objects.len() < max_rows {
        match stream
            .next_record()
            .map_err(|msg| RpcError::invalid_params(format!("invalid JSON: {msg}")))?
        {
            Some(SourceRecord::Json(obj)) => {
                for key in obj.keys() {
                    if seen_headers.insert(key.clone()) {
                        headers.push(key.clone());
                    }
                }
                objects.push(obj);
            }
            Some(SourceRecord::Csv { .. }) | None => break,
        }
    }

    let rows = objects
        .into_iter()
        .map(|obj| {
            headers
                .iter()
                .map(|key| obj.get(key).and_then(json_value_preview))
                .collect()
        })
        .collect();

    Ok(PreviewImportResult { headers, rows })
}

fn json_value_preview(field: &JsonField) -> Option<String> {
    let value = match field {
        JsonField::Number(text) => return Some(text.clone()),
        JsonField::Value(value) => value,
    };
    match value {
        JsonValue::Null => None,
        JsonValue::String(s) => Some(s.clone()),
        JsonValue::Bool(b) => Some(b.to_string()),
        JsonValue::Number(n) => Some(n.to_string()),
        JsonValue::Array(_) | JsonValue::Object(_) => serde_json::to_string(value).ok(),
    }
}

/// Streaming RFC 4180 CSV parser reading from any `BufRead`.
struct CsvStreamReader<R> {
    reader: R,
    delimiter: u8,
    eof: bool,
}

impl<R: BufRead> CsvStreamReader<R> {
    fn new(reader: R, delimiter: u8) -> Self {
        Self {
            reader,
            delimiter,
            eof: false,
        }
    }

    fn next_record(&mut self) -> Result<Option<Vec<String>>, String> {
        if self.eof {
            return Ok(None);
        }
        let mut fields: Vec<String> = Vec::new();
        let mut current: Vec<u8> = Vec::new();
        let mut in_quotes = false;
        let mut field_started = false;
        let mut record_bytes: usize = 0;

        loop {
            let mut byte = [0_u8; 1];
            let n = self
                .reader
                .read(&mut byte)
                .map_err(|err| format!("I/O error reading CSV: {err}"))?;
            if n == 0 {
                self.eof = true;
                if in_quotes {
                    return Err("unterminated quoted field at end of CSV".into());
                }
                if field_started || !fields.is_empty() {
                    fields.push(bytes_to_string(current)?);
                    return Ok(Some(fields));
                }
                return Ok(None);
            }

            let b = byte[0];
            record_bytes += 1;
            if record_bytes > MAX_RECORD_BYTES {
                return Err("CSV record exceeds maximum size of 16 MiB".into());
            }

            if in_quotes {
                if b == b'"' {
                    // Peek next byte to distinguish escaped `""` from closing quote.
                    let next = peek_byte(&mut self.reader)
                        .map_err(|err| format!("I/O error reading CSV: {err}"))?;
                    if next == Some(b'"') {
                        let _ = self.reader.read(&mut byte);
                        record_bytes += 1;
                        current.push(b'"');
                    } else {
                        in_quotes = false;
                    }
                } else {
                    current.push(b);
                }
            } else if b == b'"' && current.is_empty() {
                in_quotes = true;
                field_started = true;
            } else if b == self.delimiter {
                fields.push(bytes_to_string(std::mem::take(&mut current))?);
                field_started = true;
            } else if b == b'\r' {
                let next = peek_byte(&mut self.reader)
                    .map_err(|err| format!("I/O error reading CSV: {err}"))?;
                if next == Some(b'\n') {
                    let _ = self.reader.read(&mut byte);
                }
                if field_started || !fields.is_empty() || !current.is_empty() {
                    fields.push(bytes_to_string(current)?);
                    return Ok(Some(fields));
                }
                // Skip completely blank lines between records.
            } else if b == b'\n' {
                if field_started || !fields.is_empty() || !current.is_empty() {
                    fields.push(bytes_to_string(current)?);
                    return Ok(Some(fields));
                }
                // Skip completely blank lines between records.
            } else {
                current.push(b);
                field_started = true;
            }
        }
    }
}

/// Streaming JSON object reader supporting both JSON arrays (`[{...}, ...]`)
/// and NDJSON (`{...}\n{...}\n`).
struct JsonObjectStream<R> {
    reader: R,
    mode: JsonMode,
    done: bool,
}

#[derive(Clone, Copy)]
enum JsonMode {
    Array,
    Ndjson,
}

impl<R: BufRead> JsonObjectStream<R> {
    fn new(mut reader: R) -> Result<Self, String> {
        // Skip optional UTF-8 BOM.
        let buf = reader
            .fill_buf()
            .map_err(|err| format!("I/O error reading JSON: {err}"))?;
        if buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
            reader.consume(3);
        }
        let first = skip_whitespace(&mut reader)?;
        match first {
            None => Ok(Self {
                reader,
                mode: JsonMode::Ndjson,
                done: true,
            }),
            Some(b'[') => {
                // Consume opening `[`.
                let mut discard = [0_u8; 1];
                let _ = reader.read(&mut discard);
                Ok(Self {
                    reader,
                    mode: JsonMode::Array,
                    done: false,
                })
            }
            Some(b'{') => Ok(Self {
                reader,
                mode: JsonMode::Ndjson,
                done: false,
            }),
            Some(_) => Err(
                "JSON import expects a JSON array of objects or newline-delimited JSON objects"
                    .into(),
            ),
        }
    }

    fn next_object(&mut self) -> Result<Option<JsonRecord>, String> {
        if self.done {
            return Ok(None);
        }
        match self.mode {
            JsonMode::Ndjson => loop {
                let mut line = String::new();
                let n = self
                    .reader
                    .read_line(&mut line)
                    .map_err(|err| format!("I/O error reading NDJSON: {err}"))?;
                if n == 0 {
                    self.done = true;
                    return Ok(None);
                }
                if line.len() > MAX_RECORD_BYTES {
                    return Err("JSON record exceeds maximum size of 16 MiB".into());
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if !trimmed.starts_with('{') {
                    return Err("each NDJSON line must be a JSON object".into());
                }
                return parse_json_record(trimmed)
                    .map(Some)
                    .map_err(|err| format!("invalid NDJSON object: {err}"));
            },
            JsonMode::Array => {
                let Some(next) = skip_whitespace(&mut self.reader)? else {
                    return Err("unexpected end of JSON array (missing ']')".into());
                };
                if next == b']' {
                    let mut discard = [0_u8; 1];
                    let _ = self.reader.read(&mut discard);
                    self.done = true;
                    return Ok(None);
                }
                if next == b',' {
                    let mut discard = [0_u8; 1];
                    let _ = self.reader.read(&mut discard);
                    let Some(after_comma) = skip_whitespace(&mut self.reader)? else {
                        return Err("unexpected end of JSON array after ','".into());
                    };
                    if after_comma != b'{' {
                        return Err("JSON array elements must be objects".into());
                    }
                } else if next != b'{' {
                    return Err("JSON array elements must be objects".into());
                }

                let raw = read_balanced_json_object(&mut self.reader)?;
                let raw = String::from_utf8(raw)
                    .map_err(|_| "JSON object is not valid UTF-8".to_owned())?;
                parse_json_record(&raw).map(Some)
            }
        }
    }
}

fn read_balanced_json_object<R: Read>(reader: &mut R) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(256);
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escape = false;
    let mut byte = [0_u8; 1];

    loop {
        let n = reader
            .read(&mut byte)
            .map_err(|err| format!("I/O error reading JSON object: {err}"))?;
        if n == 0 {
            return Err("unexpected end of file inside JSON object".into());
        }
        let b = byte[0];
        out.push(b);
        if out.len() > MAX_RECORD_BYTES {
            return Err("JSON object exceeds maximum size of 16 MiB".into());
        }

        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else {
            match b {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    if depth == 0 {
                        return Err("unexpected '}' in JSON array".into());
                    }
                    depth -= 1;
                    if depth == 0 {
                        return Ok(out);
                    }
                }
                _ => {}
            }
        }
    }
}

fn skip_whitespace<R: BufRead>(reader: &mut R) -> Result<Option<u8>, String> {
    loop {
        let buf = reader
            .fill_buf()
            .map_err(|err| format!("I/O error reading JSON: {err}"))?;
        if buf.is_empty() {
            return Ok(None);
        }
        if let Some(pos) = buf.iter().position(|b| !b.is_ascii_whitespace()) {
            let found = buf[pos];
            reader.consume(pos);
            return Ok(Some(found));
        }
        let len = buf.len();
        reader.consume(len);
    }
}

fn peek_byte<R: BufRead>(reader: &mut R) -> io::Result<Option<u8>> {
    let buf = reader.fill_buf()?;
    Ok(buf.first().copied())
}

fn bytes_to_string(bytes: Vec<u8>) -> Result<String, String> {
    String::from_utf8(bytes).map_err(|_| "CSV file is not valid UTF-8".into())
}

fn parse_delimiter(raw: Option<&str>) -> Result<u8, RpcError> {
    match raw {
        None | Some("") => Ok(b','),
        Some(s) => {
            let bytes = s.as_bytes();
            if bytes.len() == 1 && !matches!(bytes[0], b'\r' | b'\n' | b'"') {
                Ok(bytes[0])
            } else {
                Err(RpcError::invalid_params(
                    "CSV delimiter must be a single ASCII character other than quote or newline",
                ))
            }
        }
    }
}

fn validate_clean_file_path(path: &Path) -> Result<(), RpcError> {
    if path.as_os_str().is_empty() {
        return Err(RpcError::invalid_params("import source path is empty"));
    }
    if !path.is_absolute() {
        return Err(RpcError::invalid_params(
            "import source path must be an absolute path",
        ));
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(RpcError::invalid_params(
                "import source path must not contain '..' components",
            ));
        }
    }
    let meta = std::fs::metadata(path).map_err(|err| {
        RpcError::invalid_params(format!("cannot read import source file: {err}"))
    })?;
    if !meta.is_file() {
        return Err(RpcError::invalid_params(
            "import source path is not a regular file",
        ));
    }
    Ok(())
}

fn format_label(format: ImportFormat) -> &'static str {
    match format {
        ImportFormat::Csv => "CSV",
        ImportFormat::Json => "JSON",
    }
}

fn invalid_query_err(message: impl Into<String>) -> QueryError {
    QueryError {
        code: ErrorCode::InvalidParams,
        message: message.into(),
        sqlstate: None,
        position: None,
    }
}

fn rpc_to_query_err(err: RpcError) -> QueryError {
    QueryError {
        code: err.data.code,
        message: err.message,
        sqlstate: err.data.sqlstate,
        position: err.data.position,
    }
}

fn engine_to_query_err(err: dbcore_engine::EngineError) -> QueryError {
    rpc_to_query_err(RpcError::from(err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn preview_csv_handles_quotes_newlines_and_custom_delimiter() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sample.csv");
        let mut file = File::create(&path).expect("create");
        writeln!(file, "\u{feff}id;name;note").expect("write");
        writeln!(file, "1;\"Alice; \"\"A\"\"\";\"line1\nline2\"").expect("write");
        writeln!(file, "2;Bob;plain").expect("write");

        let res = preview_import(&PreviewImportParams {
            source_path: path.to_string_lossy().into_owned(),
            format: ImportFormat::Csv,
            delimiter: Some(";".into()),
            has_header: Some(true),
            max_rows: Some(10),
        })
        .expect("preview");

        assert_eq!(res.headers, vec!["id", "name", "note"]);
        assert_eq!(res.rows.len(), 2);
        assert_eq!(
            res.rows[0],
            vec![
                Some("1".into()),
                Some("Alice; \"A\"".into()),
                Some("line1\nline2".into())
            ]
        );
        assert_eq!(
            res.rows[1],
            vec![Some("2".into()), Some("Bob".into()), Some("plain".into())]
        );
    }

    #[test]
    fn preview_json_supports_both_array_and_ndjson() {
        let dir = tempfile::tempdir().expect("tempdir");

        let arr_path = dir.path().join("array.json");
        std::fs::write(
            &arr_path,
            r#"[{"id": 1, "name": "Ada", "meta": {"ok": true}}, {"id": 2, "name": null, "extra": 9}]"#,
        )
        .expect("write");
        let arr = preview_import(&PreviewImportParams {
            source_path: arr_path.to_string_lossy().into_owned(),
            format: ImportFormat::Json,
            delimiter: None,
            has_header: None,
            max_rows: Some(5),
        })
        .expect("preview array");
        assert_eq!(arr.headers, vec!["id", "meta", "name", "extra"]);
        assert_eq!(arr.rows.len(), 2);
        assert_eq!(arr.rows[1][2], None);
        assert_eq!(arr.rows[1][3], Some("9".into()));

        let ndjson_path = dir.path().join("lines.ndjson");
        std::fs::write(
            &ndjson_path,
            "{\"id\": 10, \"label\": \"x\"}\n\n{\"id\": 20, \"label\": \"y\"}\n",
        )
        .expect("write");
        let nd = preview_import(&PreviewImportParams {
            source_path: ndjson_path.to_string_lossy().into_owned(),
            format: ImportFormat::Json,
            delimiter: None,
            has_header: None,
            max_rows: Some(5),
        })
        .expect("preview ndjson");
        assert_eq!(nd.headers, vec!["id", "label"]);
        assert_eq!(nd.rows.len(), 2);
        assert_eq!(nd.rows[0], vec![Some("10".into()), Some("x".into())]);
    }

    #[test]
    fn csv_booleans_follow_mysql_tinyint_one_columns() {
        assert_eq!(
            csv_cell_to_value(Some("true"), "tinyint(1)", true),
            CellValue::Bool(true)
        );
        assert_eq!(
            csv_cell_to_value(Some("0"), "tinyint(1) unsigned", true),
            CellValue::Bool(false)
        );
        assert_eq!(
            csv_cell_to_value(Some("7"), "tinyint(4)", true),
            CellValue::Int(7)
        );
    }

    #[test]
    fn json_numbers_keep_their_exact_text() {
        let record =
            parse_json_record(r#"{"amount": 12345678901234.000001, "id": 9007199254740995}"#)
                .expect("record");
        assert_eq!(
            json_cell_to_value(record.get("amount"), "numeric(30,6)"),
            CellValue::Decimal("12345678901234.000001".into())
        );
        assert_eq!(
            json_cell_to_value(record.get("amount"), "text"),
            CellValue::Decimal("12345678901234.000001".into())
        );
        assert_eq!(
            json_cell_to_value(record.get("id"), "bigint"),
            CellValue::Int(9_007_199_254_740_995)
        );
        assert_eq!(
            json_value_preview(record.get("amount").expect("amount")).as_deref(),
            Some("12345678901234.000001")
        );
    }
}
