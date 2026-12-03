//! A SQLite connection whose every call runs on Tokio's blocking pool.

use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dbcore_domain::{
    CancelHandle, CellValue, ColumnMeta, DbConnection, DbError, ExecSummary, IntrospectQuery,
    ParameterizedStatement, ResultRow, RowSink, SchemaNode, SchemaNodeKind, SinkError, Statement,
    TableColumnInfo, TableConstraintInfo, TableDescription, TableForeignKeyInfo, TableIndexInfo,
};
use rusqlite::Connection;
use rusqlite::types::{Value as SqliteValue, ValueRef};
use tokio::sync::mpsc;

use crate::error::map_error;

/// Rows per batch sent from the blocking thread to the async sink.
const BATCH_ROWS: usize = 256;
/// A partial batch is flushed after this long so slow queries still show
/// their first rows quickly.
const BATCH_MAX_AGE: Duration = Duration::from_millis(20);
/// Batches buffered between the threads. The bound gives backpressure.
const CHANNEL_BATCHES: usize = 4;
const CANCEL_CHECK_OPS: i32 = 1_000;

enum Chunk {
    Columns(Vec<ColumnMeta>),
    Rows(Vec<ResultRow>),
}

pub(crate) struct SqliteConnection {
    /// Moved into each blocking call and back. `None` only if a blocking call
    /// panicked, which leaves the connection lost.
    conn: Option<Connection>,
    interrupt: Arc<rusqlite::InterruptHandle>,
    prepared_cancel: Option<Arc<SqliteCancelHandle>>,
    version: String,
}

impl SqliteConnection {
    pub(crate) fn new(conn: Connection) -> Self {
        let interrupt = Arc::new(conn.get_interrupt_handle());
        Self {
            conn: Some(conn),
            interrupt,
            prepared_cancel: None,
            version: format!("SQLite {}", rusqlite::version()),
        }
    }

    fn new_cancel_handle(&self) -> Arc<SqliteCancelHandle> {
        Arc::new(SqliteCancelHandle {
            cancelled: AtomicBool::new(false),
            interrupt: Mutex::new(Some(self.interrupt.clone())),
        })
    }

    fn take_conn(&mut self) -> Result<Connection, DbError> {
        self.conn.take().ok_or_else(|| {
            DbError::session_lost("the SQLite connection was lost after an earlier failure")
        })
    }

    /// Runs `f` on the blocking pool with exclusive access to the connection.
    async fn blocking<T, F>(&mut self, f: F) -> Result<T, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, DbError> + Send + 'static,
    {
        let mut conn = self.take_conn()?;
        let (conn, out) = tokio::task::spawn_blocking(move || {
            let out = f(&mut conn);
            (conn, out)
        })
        .await
        .map_err(join_error)?;
        self.conn = Some(conn);
        out
    }
}

impl std::fmt::Debug for SqliteConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteConnection")
            .field("version", &self.version)
            .field("open", &self.conn.is_some())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl DbConnection for SqliteConnection {
    async fn is_transaction_open(&mut self) -> Result<Option<bool>, DbError> {
        Ok(self.conn.as_ref().map(|conn| !conn.is_autocommit()))
    }

    fn cancel_handle(&mut self) -> Arc<dyn CancelHandle> {
        let handle = self.new_cancel_handle();
        if let Some(previous) = self.prepared_cancel.replace(handle.clone()) {
            previous.disarm();
        }
        handle
    }

    fn server_version(&self) -> String {
        self.version.clone()
    }

    async fn execute_query(
        &mut self,
        statement: &Statement,
        sink: &mut dyn RowSink,
    ) -> Result<ExecSummary, DbError> {
        let mut conn = self.take_conn()?;
        let cancel = self
            .prepared_cancel
            .take()
            .unwrap_or_else(|| self.new_cancel_handle());
        let worker_cancel = cancel.clone();
        let sql = statement.sql.clone();
        let (tx, mut rx) = mpsc::channel(CHANNEL_BATCHES);
        let task = tokio::task::spawn_blocking(move || {
            let out = run_cancellable(&mut conn, &sql, &tx, worker_cancel);
            (conn, out)
        });

        let mut stopped = None;
        'recv: while let Some(chunk) = rx.recv().await {
            match chunk {
                Chunk::Columns(columns) => {
                    if let Err(err) = sink.columns(columns).await {
                        stopped = Some(err);
                        break 'recv;
                    }
                }
                Chunk::Rows(rows) => {
                    for row in rows {
                        if let Err(err) = sink.row(row).await {
                            stopped = Some(err);
                            break 'recv;
                        }
                    }
                }
            }
        }
        // Closing the channel makes the blocking side's next send fail, so it
        // stops stepping and finalizes the statement.
        drop(rx);
        if stopped.is_some() {
            cancel.cancel().await?;
        }

        let outcome = task.await;
        cancel.disarm();
        let (conn, out) = outcome.map_err(join_error)?;
        self.conn = Some(conn);
        match stopped {
            Some(err) => Err(err.into()),
            None => out,
        }
    }

    async fn introspect(&mut self, query: IntrospectQuery) -> Result<Vec<SchemaNode>, DbError> {
        let IntrospectQuery::Path(path) = query else {
            return Ok(Vec::new());
        };
        self.blocking(move |conn| introspect(conn, &path)).await
    }

    async fn describe_table(&mut self, path: &[String]) -> Result<TableDescription, DbError> {
        let path = path.to_vec();
        self.blocking(move |conn| describe_table_sync(conn, &path))
            .await
    }

    async fn execute_parameterized(
        &mut self,
        statement: &ParameterizedStatement,
    ) -> Result<u64, DbError> {
        let sql = statement.sql.clone();
        let params: Vec<SqliteValue> = statement.params.iter().map(cell_to_sqlite).collect();
        self.blocking(move |conn| {
            let mut stmt = conn.prepare(&sql).map_err(map_error)?;
            let changed = stmt
                .execute(rusqlite::params_from_iter(params))
                .map_err(map_error)?;
            Ok(u64::try_from(changed).unwrap_or(u64::MAX))
        })
        .await
    }

    async fn ping(&mut self) -> Result<(), DbError> {
        self.blocking(|conn| {
            conn.query_row("SELECT 1", [], |_| Ok(()))
                .map_err(map_error)
        })
        .await
    }
}

fn run_cancellable(
    conn: &mut Connection,
    sql: &str,
    tx: &mpsc::Sender<Chunk>,
    cancel: Arc<SqliteCancelHandle>,
) -> Result<ExecSummary, DbError> {
    if cancel.is_cancelled() {
        return Err(DbError::cancelled());
    }
    let check_cancel = cancel.clone();
    conn.progress_handler(CANCEL_CHECK_OPS, Some(move || check_cancel.is_cancelled()))
        .map_err(map_error)?;
    let outcome = run_statement(conn, sql, tx, &cancel);
    conn.progress_handler(0, None::<fn() -> bool>)
        .map_err(map_error)?;
    outcome
}

/// Runs on the blocking pool: prepares, steps, and batches rows to `tx`.
fn run_statement(
    conn: &Connection,
    sql: &str,
    tx: &mpsc::Sender<Chunk>,
    cancel: &SqliteCancelHandle,
) -> Result<ExecSummary, DbError> {
    let changes_before = conn.total_changes();
    let mut stmt = conn.prepare(sql).map_err(map_error)?;
    let column_count = stmt.column_count();
    let returns_rows = column_count > 0;
    if returns_rows {
        let columns = stmt
            .columns()
            .map(|c| ColumnMeta::new(c.name(), c.decl_type().map(str::to_owned)))
            .collect();
        send(tx, Chunk::Columns(columns))?;
    }

    if cancel.is_cancelled() {
        return Err(DbError::cancelled());
    }
    let mut rows = stmt.raw_query();
    let mut batch = Vec::with_capacity(BATCH_ROWS);
    let mut batch_started = Instant::now();
    let mut returned: u64 = 0;
    while let Some(row) = rows.next().map_err(map_error)? {
        let values = (0..column_count)
            .map(|i| row.get_ref(i).map(map_value).map_err(map_error))
            .collect::<Result<ResultRow, DbError>>()?;
        batch.push(values);
        returned += 1;
        if returned == 1
            || batch.len() >= BATCH_ROWS
            || (batch.len().is_multiple_of(32) && batch_started.elapsed() >= BATCH_MAX_AGE)
        {
            send(
                tx,
                Chunk::Rows(mem::replace(&mut batch, Vec::with_capacity(BATCH_ROWS))),
            )?;
            batch_started = Instant::now();
        }
    }
    if !batch.is_empty() {
        send(tx, Chunk::Rows(batch))?;
    }
    drop(rows);

    let rows_affected = (!returns_rows).then(|| conn.total_changes() - changes_before);
    Ok(ExecSummary {
        rows_returned: returned,
        rows_affected,
        returns_rows,
    })
}

fn send(tx: &mpsc::Sender<Chunk>, chunk: Chunk) -> Result<(), DbError> {
    tx.blocking_send(chunk)
        .map_err(|_| DbError::from(SinkError::Closed))
}

/// SQLite has five storage classes; declared types such as `DECIMAL` or
/// `DATETIME` are stored as one of them, so the mapping follows the storage
/// class. Invalid UTF-8 in `TEXT` is shown with replacement characters.
fn map_value(value: ValueRef<'_>) -> CellValue {
    match value {
        ValueRef::Null => CellValue::Null,
        ValueRef::Integer(i) => CellValue::Int(i),
        ValueRef::Real(f) => CellValue::Float(f),
        ValueRef::Text(t) => CellValue::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => CellValue::Bytes(b.to_vec()),
    }
}

fn introspect(conn: &Connection, path: &[String]) -> Result<Vec<SchemaNode>, DbError> {
    match path {
        [] => {
            let mut stmt = conn
                .prepare(
                    "SELECT name, type FROM sqlite_schema \
                     WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
                     ORDER BY name",
                )
                .map_err(map_error)?;
            let nodes = stmt
                .query_map([], |row| {
                    let kind: String = row.get(1)?;
                    Ok(SchemaNode {
                        kind: if kind == "view" {
                            SchemaNodeKind::View
                        } else {
                            SchemaNodeKind::Table
                        },
                        name: row.get(0)?,
                        detail: None,
                        has_children: true,
                    })
                })
                .map_err(map_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_error)?;
            Ok(nodes)
        }
        [table] => {
            let mut stmt = conn
                .prepare(
                    "SELECT name, type, \"notnull\", pk FROM pragma_table_info(?1) ORDER BY cid",
                )
                .map_err(map_error)?;
            let mut nodes = stmt
                .query_map([table], |row| {
                    let mut detail: String = row.get(1)?;
                    if row.get::<_, bool>(2)? {
                        detail.push_str(" NOT NULL");
                    }
                    if row.get::<_, i64>(3)? > 0 {
                        detail.push_str(" PRIMARY KEY");
                    }
                    Ok(SchemaNode {
                        kind: SchemaNodeKind::Column,
                        name: row.get(0)?,
                        detail: Some(detail.trim().to_owned()).filter(|d| !d.is_empty()),
                        has_children: false,
                    })
                })
                .map_err(map_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_error)?;

            // Indexes, with the indexed columns as detail. Automatic indexes
            // for PRIMARY KEY/UNIQUE constraints are included: they matter
            // when reading a query plan.
            let mut stmt = conn
                .prepare(
                    "SELECT il.name, il.\"unique\", \
                            (SELECT group_concat(COALESCE(ii.name, '<expr>'), ', ') \
                             FROM (SELECT name FROM pragma_index_info(il.name) ORDER BY seqno) ii) \
                     FROM pragma_index_list(?1) il ORDER BY il.name",
                )
                .map_err(map_error)?;
            let indexes = stmt
                .query_map([table], |row| {
                    let unique: bool = row.get(1)?;
                    let columns: Option<String> = row.get(2)?;
                    let columns = columns.unwrap_or_default();
                    Ok(SchemaNode {
                        kind: SchemaNodeKind::Index,
                        name: row.get(0)?,
                        detail: Some(if unique {
                            format!("UNIQUE ({columns})")
                        } else {
                            format!("({columns})")
                        }),
                        has_children: false,
                    })
                })
                .map_err(map_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_error)?;
            nodes.extend(indexes);

            // Foreign keys are unnamed in SQLite; name them by id and target.
            let mut stmt = conn
                .prepare(
                    "SELECT id, \"table\", group_concat(\"from\", ', '), group_concat(\"to\", ', ') \
                     FROM (SELECT id, \"table\", \"from\", \"to\" FROM pragma_foreign_key_list(?1) ORDER BY id, seq) \
                     GROUP BY id, \"table\" ORDER BY id",
                )
                .map_err(map_error)?;
            let foreign_keys = stmt
                .query_map([table], |row| {
                    let id: i64 = row.get(0)?;
                    let target: String = row.get(1)?;
                    let from: String = row.get(2)?;
                    let to: Option<String> = row.get(3)?;
                    let detail = match to.filter(|cols| !cols.is_empty()) {
                        Some(cols) => format!("FOREIGN KEY ({from}) REFERENCES {target}({cols})"),
                        None => format!("FOREIGN KEY ({from}) REFERENCES {target}"),
                    };
                    Ok(SchemaNode {
                        kind: SchemaNodeKind::ForeignKey,
                        name: format!("fk_{id}_{target}"),
                        detail: Some(detail),
                        has_children: false,
                    })
                })
                .map_err(map_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_error)?;
            nodes.extend(foreign_keys);
            Ok(nodes)
        }
        _ => Ok(Vec::new()),
    }
}

fn cell_to_sqlite(value: &CellValue) -> SqliteValue {
    match value {
        CellValue::Null => SqliteValue::Null,
        CellValue::Bool(b) => SqliteValue::Integer(i64::from(*b)),
        CellValue::Int(i) => SqliteValue::Integer(*i),
        CellValue::Float(f) => SqliteValue::Real(*f),
        CellValue::Decimal(s) | CellValue::Text(s) | CellValue::Json(s) => {
            SqliteValue::Text(s.clone())
        }
        CellValue::Bytes(b) => SqliteValue::Blob(b.clone()),
        CellValue::Uuid(u) => SqliteValue::Text(u.hyphenated().to_string()),
        CellValue::Date(d) => SqliteValue::Text(d.to_string()),
        CellValue::Time(t) => SqliteValue::Text(t.to_string()),
        CellValue::Timestamp(ts) => SqliteValue::Text(ts.to_string()),
        CellValue::TimestampTz(ts) => SqliteValue::Text(ts.to_string()),
        CellValue::Array(_) => SqliteValue::Text(format!("{value:?}")),
        CellValue::Other(o) => SqliteValue::Text(o.text.clone()),
    }
}

fn describe_table_sync(conn: &Connection, path: &[String]) -> Result<TableDescription, DbError> {
    let (schema, table) = match path {
        [table] => ("main", table.as_str()),
        [schema, table] => (schema.as_str(), table.as_str()),
        _ => {
            return Err(DbError::new(
                dbcore_domain::ErrorCode::SqlError,
                "expected a SQLite table path",
            ));
        }
    };
    let (kind, ddl): (String, String) = conn
        .query_row(
            "SELECT type, COALESCE(sql, '') FROM sqlite_master WHERE name = ?1 AND type IN ('table', 'view')",
            [table],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(map_error)?;
    let is_view = kind == "view";
    let ddl_upper = ddl.to_ascii_uppercase();

    let mut stmt = conn
        .prepare("SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info(?1) ORDER BY cid")
        .map_err(map_error)?;
    let mut pk_pairs: Vec<(i64, String)> = Vec::new();
    let columns = stmt
        .query_map([table], |row| {
            let name: String = row.get(0)?;
            let data_type: String = row.get(1)?;
            let not_null: bool = row.get(2)?;
            let default_value: Option<String> = row.get(3)?;
            let pk_order: i64 = row.get(4)?;
            let is_pk = pk_order > 0;
            if is_pk {
                pk_pairs.push((pk_order, name.clone()));
            }
            let is_auto = is_pk
                && data_type.eq_ignore_ascii_case("INTEGER")
                && ddl_upper.contains("AUTOINCREMENT");
            Ok(TableColumnInfo {
                name,
                data_type,
                nullable: !not_null,
                default_value,
                is_primary_key: is_pk,
                is_auto_increment: is_auto,
                comment: None,
            })
        })
        .map_err(map_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_error)?;
    pk_pairs.sort_by_key(|(order, _)| *order);
    let primary_key: Vec<String> = pk_pairs.into_iter().map(|(_, name)| name).collect();

    let mut stmt = conn
        .prepare("SELECT name, \"unique\", origin FROM pragma_index_list(?1) ORDER BY seq")
        .map_err(map_error)?;
    let index_rows: Vec<(String, bool, String)> = stmt
        .query_map([table], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map_err(map_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_error)?;
    let mut indexes = Vec::with_capacity(index_rows.len());
    for (idx_name, unique, origin) in index_rows {
        let mut info_stmt = conn
            .prepare("SELECT COALESCE(name, '<expr>') FROM pragma_index_info(?1) ORDER BY seqno")
            .map_err(map_error)?;
        let cols: Vec<String> = info_stmt
            .query_map([&idx_name], |row| row.get(0))
            .map_err(map_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_error)?;
        indexes.push(TableIndexInfo {
            name: idx_name,
            columns: cols,
            unique,
            primary: origin == "pk",
        });
    }

    let mut fk_stmt = conn
        .prepare(
            "SELECT id, \"table\", \"from\", \"to\", on_update, on_delete \
             FROM pragma_foreign_key_list(?1) ORDER BY id, seq",
        )
        .map_err(map_error)?;
    let fk_rows: Vec<(i64, String, String, Option<String>, String, String)> = fk_stmt
        .query_map([table], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .map_err(map_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_error)?;
    let mut foreign_keys: Vec<TableForeignKeyInfo> = Vec::new();
    for (id, target, from_col, to_col, on_update, on_delete) in fk_rows {
        let fk_name = format!("fk_{id}_{target}");
        if let Some(last) = foreign_keys.last_mut().filter(|fk| fk.name == fk_name) {
            last.columns.push(from_col);
            if let Some(to_c) = to_col {
                last.referenced_columns.push(to_c);
            }
        } else {
            foreign_keys.push(TableForeignKeyInfo {
                name: fk_name,
                columns: vec![from_col],
                referenced_table: target,
                referenced_columns: to_col.into_iter().collect(),
                on_update: Some(on_update).filter(|s| !s.is_empty()),
                on_delete: Some(on_delete).filter(|s| !s.is_empty()),
            });
        }
    }

    let mut constraints = Vec::new();
    if !primary_key.is_empty() {
        constraints.push(TableConstraintInfo {
            name: "PRIMARY KEY".into(),
            kind: "PRIMARY KEY".into(),
            definition: Some(format!("({})", primary_key.join(", "))),
        });
    }

    Ok(TableDescription {
        schema: Some(schema.to_owned()),
        name: table.to_owned(),
        is_view,
        columns,
        primary_key,
        indexes,
        foreign_keys,
        constraints,
        comment: None,
        ddl,
    })
}

fn join_error(err: tokio::task::JoinError) -> DbError {
    if err.is_panic() {
        DbError::session_lost("the SQLite worker panicked; the connection was closed")
    } else {
        DbError::session_lost("the SQLite worker was cancelled")
    }
}

struct SqliteCancelHandle {
    cancelled: AtomicBool,
    /// Clearing the handle and interrupting are serialized so a retained
    /// cancellation handle cannot interrupt a later statement.
    interrupt: Mutex<Option<Arc<rusqlite::InterruptHandle>>>,
}

impl SqliteCancelHandle {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    fn disarm(&self) {
        self.interrupt
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

#[async_trait]
impl CancelHandle for SqliteCancelHandle {
    async fn cancel(&self) -> Result<(), DbError> {
        self.cancelled.store(true, Ordering::Relaxed);
        let interrupt = self
            .interrupt
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(handle) = interrupt.as_ref() {
            handle.interrupt();
        }
        Ok(())
    }
}
