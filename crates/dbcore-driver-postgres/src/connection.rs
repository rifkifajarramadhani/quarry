//! One PostgreSQL session.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use dbcore_domain::{
    CancelHandle, CellValue, ColumnMeta, Credentials, DbConnection, DbError, ExecSummary,
    IntrospectQuery, Notice, NoticeSeverity, ResultRow, RowSink, SchemaNode, SchemaNodeKind,
    SinkError, Statement,
};
use futures::{StreamExt as _, pin_mut};
use jiff::tz::TimeZone;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_postgres::types::{FromSql, ToSql, Type};
use tokio_postgres::{AsyncMessage, CancelToken, Client, SimpleQueryMessage};

use crate::decode::{binary_value, is_binary_supported, text_value};
use crate::error::{map_error, redact};
use crate::tls::RustlsConnect;

/// Notices buffered between statements; a flood beyond this is counted and
/// dropped instead of growing memory.
const NOTICE_BUFFER: usize = 1000;

pub(crate) struct PostgresConnection {
    client: Client,
    cancel_token: CancelToken,
    tls: RustlsConnect,
    notices: mpsc::Receiver<Notice>,
    credentials: Credentials,
    time_zone: Arc<RwLock<TimeZone>>,
    dropped_notices: Arc<AtomicUsize>,
    driver_task: JoinHandle<()>,
    version: String,
    prepared_cancel: Option<Arc<PostgresCancelHandle>>,
}

impl PostgresConnection {
    /// Wraps a connected client and starts the task that drives the
    /// connection and forwards server notices.
    pub(crate) async fn start<S, T>(
        client: Client,
        mut connection: tokio_postgres::Connection<S, T>,
        tls: RustlsConnect,
        credentials: Credentials,
    ) -> Result<Self, DbError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (tx, notices) = mpsc::channel(NOTICE_BUFFER);
        let dropped_notices = Arc::new(AtomicUsize::new(0));
        let dropped = dropped_notices.clone();
        let mut zone_name = connection.parameter("TimeZone").map(str::to_owned);
        let time_zone = Arc::new(RwLock::new(parse_zone(zone_name.as_deref())));
        let reported_zone = time_zone.clone();
        let notice_credentials = credentials.clone();
        let driver_task = tokio::spawn(async move {
            let messages = futures::stream::poll_fn(move |cx| {
                let poll = connection.poll_message(cx);
                // SET TIME ZONE publishes a new parameter on the same connection.
                let current = connection.parameter("TimeZone");
                if current != zone_name.as_deref() {
                    *reported_zone
                        .write()
                        .unwrap_or_else(PoisonError::into_inner) = parse_zone(current);
                    zone_name = current.map(str::to_owned);
                }
                poll
            });
            pin_mut!(messages);
            while let Some(message) = messages.next().await {
                match message {
                    Ok(AsyncMessage::Notice(notice)) => {
                        let notice = Notice {
                            severity: if notice.severity() == "WARNING" {
                                NoticeSeverity::Warning
                            } else {
                                NoticeSeverity::Info
                            },
                            message: redact(
                                notice.message().to_owned(),
                                notice_credentials.password(),
                            ),
                            sqlstate: Some(notice.code().code().to_owned()),
                        };
                        if tx.try_send(notice).is_err() {
                            dropped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        let code = map_error(&err, notice_credentials.password()).code;
                        tracing::debug!(%code, "postgres connection ended");
                        break;
                    }
                }
            }
        });

        let version = client
            .simple_query("SHOW server_version")
            .await
            .map_err(|err| map_error(&err, credentials.password()))?
            .into_iter()
            .find_map(|message| match message {
                SimpleQueryMessage::Row(row) => row.get(0).map(str::to_owned),
                _ => None,
            })
            .unwrap_or_default();
        Ok(Self {
            cancel_token: client.cancel_token(),
            client,
            tls,
            notices,
            credentials,
            time_zone,
            dropped_notices,
            driver_task,
            version: format!("PostgreSQL {version}"),
            prepared_cancel: None,
        })
    }

    fn new_cancel_handle(&self) -> Arc<PostgresCancelHandle> {
        Arc::new(PostgresCancelHandle {
            token: self.cancel_token.clone(),
            tls: self.tls.clone(),
            armed: AtomicBool::new(true),
            sent: AtomicBool::new(false),
        })
    }

    /// Hands buffered notices to the sink.
    fn drain_notices(&mut self, sink: &mut dyn RowSink) {
        while let Ok(notice) = self.notices.try_recv() {
            sink.notice(notice);
        }
        let dropped = self.dropped_notices.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            sink.notice(Notice::new(
                NoticeSeverity::Warning,
                format!("{dropped} more notices were not shown"),
            ));
        }
    }

    async fn run(
        &self,
        sql: &str,
        sink: &mut dyn RowSink,
        cancel: &PostgresCancelHandle,
    ) -> Result<ExecSummary, DbError> {
        if cancel.sent.load(Ordering::SeqCst) {
            return Err(DbError::cancelled());
        }
        // Preparing never executes the statement, so choosing a protocol
        // afterwards cannot run anything twice.
        match self.client.prepare(sql).await {
            Ok(prepared)
                if prepared
                    .columns()
                    .iter()
                    .all(|c| is_binary_supported(c.type_())) =>
            {
                self.run_extended(&prepared, sink, cancel).await
            }
            Ok(prepared) => {
                let types: Vec<Type> = prepared
                    .columns()
                    .iter()
                    .map(|c| c.type_().clone())
                    .collect();
                self.run_simple(sql, Some(&types), sink, cancel).await
            }
            // Some statements cannot be prepared; the simple protocol runs
            // them (or reports the same error once).
            Err(err) if err.as_db_error().is_some() => {
                self.run_simple(sql, None, sink, cancel).await
            }
            Err(err) => Err(map_error(&err, self.credentials.password())),
        }
    }

    /// Typed results over the extended protocol, decoded from binary.
    async fn run_extended(
        &self,
        prepared: &tokio_postgres::Statement,
        sink: &mut dyn RowSink,
        cancel: &PostgresCancelHandle,
    ) -> Result<ExecSummary, DbError> {
        let types: Vec<Type> = prepared
            .columns()
            .iter()
            .map(|c| c.type_().clone())
            .collect();
        let returns_rows = !types.is_empty();
        if returns_rows {
            let columns = prepared
                .columns()
                .iter()
                .map(|c| ColumnMeta::new(c.name(), Some(c.type_().name().to_owned())))
                .collect();
            sink.columns(columns).await?;
        }
        let no_params: [&(dyn ToSql + Sync); 0] = [];
        let stream = self
            .client
            .query_raw(prepared, no_params)
            .await
            .map_err(|err| map_error(&err, self.credentials.password()))?;
        pin_mut!(stream);

        let mut stopped = None;
        let mut returned: u64 = 0;
        while let Some(row) = stream.next().await {
            let row = match row {
                Ok(row) => row,
                // After an early stop the server reports the cancel; the
                // sink's reason is the real outcome.
                Err(_) if stopped.is_some() => break,
                Err(err) => return Err(map_error(&err, self.credentials.password())),
            };
            if stopped.is_some() {
                continue; // Draining until the server ends the statement.
            }
            let values: ResultRow = {
                let zone = self
                    .time_zone
                    .read()
                    .unwrap_or_else(PoisonError::into_inner);
                (0..types.len())
                    .map(|i| match row.try_get::<_, Option<Raw<'_>>>(i) {
                        Ok(raw) => with_zone(binary_value(&types[i], raw.map(|r| r.0)), &zone),
                        Err(_) => CellValue::Null,
                    })
                    .collect()
            };
            if let Err(err) = sink.row(values).await {
                stop(cancel, &mut stopped, err).await;
            } else {
                returned += 1;
            }
        }
        if let Some(err) = stopped {
            return Err(err.into());
        }
        Ok(ExecSummary {
            rows_returned: returned,
            rows_affected: (!returns_rows).then(|| stream.rows_affected()).flatten(),
            returns_rows,
        })
    }

    /// Text results over the simple protocol. `types` come from preparing
    /// the statement, when that worked.
    async fn run_simple(
        &self,
        sql: &str,
        types: Option<&[Type]>,
        sink: &mut dyn RowSink,
        cancel: &PostgresCancelHandle,
    ) -> Result<ExecSummary, DbError> {
        let stream = self
            .client
            .simple_query_raw(sql)
            .await
            .map_err(|err| map_error(&err, self.credentials.password()))?;
        pin_mut!(stream);

        let mut stopped = None;
        let mut described = false;
        let mut extra_results = false;
        let mut returned: u64 = 0;
        let mut affected = None;
        while let Some(message) = stream.next().await {
            let message = match message {
                Ok(message) => message,
                Err(_) if stopped.is_some() => break,
                Err(err) => return Err(map_error(&err, self.credentials.password())),
            };
            if stopped.is_some() {
                continue;
            }
            match message {
                SimpleQueryMessage::RowDescription(columns) => {
                    if described {
                        // The splitter hands one statement at a time, so a
                        // second result set means the text held more than
                        // one; keep the first.
                        extra_results = true;
                        continue;
                    }
                    described = true;
                    let meta = columns
                        .iter()
                        .enumerate()
                        .map(|(i, c)| {
                            let ty = types.and_then(|t| t.get(i));
                            ColumnMeta::new(c.name(), ty.map(|t| t.name().to_owned()))
                        })
                        .collect();
                    if let Err(err) = sink.columns(meta).await {
                        stop(cancel, &mut stopped, err).await;
                    }
                }
                SimpleQueryMessage::Row(row) if !extra_results => {
                    let values: ResultRow = (0..row.len())
                        .map(|i| text_value(types.and_then(|t| t.get(i)), row.get(i)))
                        .collect();
                    if let Err(err) = sink.row(values).await {
                        stop(cancel, &mut stopped, err).await;
                    } else {
                        returned += 1;
                    }
                }
                SimpleQueryMessage::CommandComplete(n) if !described => affected = Some(n),
                _ => {}
            }
        }
        if let Some(err) = stopped {
            return Err(err.into());
        }
        if extra_results {
            sink.notice(Notice::new(
                NoticeSeverity::Warning,
                "the statement returned more than one result set; only the first is shown",
            ));
        }
        Ok(ExecSummary {
            rows_returned: returned,
            rows_affected: affected,
            returns_rows: described,
        })
    }

    async fn rows<T>(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<T>, DbError>
    where
        T: for<'a> TryFrom<&'a tokio_postgres::Row, Error = tokio_postgres::Error>,
    {
        self.client
            .query(sql, params)
            .await
            .and_then(|rows| rows.iter().map(T::try_from).collect())
            .map_err(|err| map_error(&err, self.credentials.password()))
    }
}

/// Records why the sink stopped and cancels the statement on the server.
async fn stop(cancel: &PostgresCancelHandle, stopped: &mut Option<SinkError>, err: SinkError) {
    *stopped = Some(err);
    if let Err(cancel_err) = cancel.cancel().await {
        tracing::warn!(code = %cancel_err.code, "cancelling after the sink stopped failed");
    }
}

impl Drop for PostgresConnection {
    fn drop(&mut self) {
        self.driver_task.abort();
    }
}

impl std::fmt::Debug for PostgresConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresConnection")
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl DbConnection for PostgresConnection {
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
        let cancel = self
            .prepared_cancel
            .take()
            .unwrap_or_else(|| self.new_cancel_handle());
        let outcome = self.run(&statement.sql, sink, &cancel).await;
        cancel.disarm();
        self.drain_notices(sink);
        outcome
    }

    async fn introspect(&mut self, query: IntrospectQuery) -> Result<Vec<SchemaNode>, DbError> {
        match query.path.as_slice() {
            [] => {
                let rows: Vec<Named> = self
                    .rows(
                        "SELECT nspname::text FROM pg_catalog.pg_namespace \
                         WHERE nspname !~ '^pg_' AND nspname <> 'information_schema' \
                         ORDER BY 1",
                        &[],
                    )
                    .await?;
                Ok(rows
                    .into_iter()
                    .map(|r| node(SchemaNodeKind::Schema, r.0, None, true))
                    .collect())
            }
            [schema] => {
                let rows: Vec<Relation> = self
                    .rows(
                        "SELECT c.relname::text, c.relkind::text FROM pg_catalog.pg_class c \
                         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                         WHERE n.nspname = $1 AND c.relkind IN ('r', 'p', 'v', 'm', 'f') \
                         ORDER BY 1",
                        &[schema],
                    )
                    .await?;
                Ok(rows
                    .into_iter()
                    .map(|Relation(name, kind)| {
                        let (node_kind, detail) = match kind.as_str() {
                            "v" => (SchemaNodeKind::View, None),
                            "m" => (SchemaNodeKind::View, Some("materialized view")),
                            "p" => (SchemaNodeKind::Table, Some("partitioned")),
                            "f" => (SchemaNodeKind::Table, Some("foreign table")),
                            _ => (SchemaNodeKind::Table, None),
                        };
                        node(node_kind, name, detail.map(str::to_owned), true)
                    })
                    .collect())
            }
            [schema, table] => {
                let columns: Vec<ColumnRow> = self
                    .rows(
                        "SELECT a.attname::text, pg_catalog.format_type(a.atttypid, a.atttypmod), \
                                a.attnotnull, \
                                COALESCE(a.attnum = ANY(pk.conkey), false) \
                         FROM pg_catalog.pg_attribute a \
                         JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
                         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                         LEFT JOIN pg_catalog.pg_constraint pk \
                           ON pk.conrelid = c.oid AND pk.contype = 'p' \
                         WHERE n.nspname = $1 AND c.relname = $2 \
                           AND a.attnum > 0 AND NOT a.attisdropped \
                         ORDER BY a.attnum",
                        &[schema, table],
                    )
                    .await?;
                let indexes: Vec<Relation> = self
                    .rows(
                        "SELECT i.relname::text, pg_catalog.pg_get_indexdef(i.oid) \
                         FROM pg_catalog.pg_index x \
                         JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid \
                         JOIN pg_catalog.pg_class c ON c.oid = x.indrelid \
                         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                         WHERE n.nspname = $1 AND c.relname = $2 ORDER BY 1",
                        &[schema, table],
                    )
                    .await?;
                let foreign_keys: Vec<Relation> = self
                    .rows(
                        "SELECT con.conname::text, pg_catalog.pg_get_constraintdef(con.oid) \
                         FROM pg_catalog.pg_constraint con \
                         JOIN pg_catalog.pg_class c ON c.oid = con.conrelid \
                         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                         WHERE con.contype = 'f' AND n.nspname = $1 AND c.relname = $2 \
                         ORDER BY 1",
                        &[schema, table],
                    )
                    .await?;
                let mut nodes: Vec<SchemaNode> = columns
                    .into_iter()
                    .map(|c| {
                        let mut detail = c.type_name;
                        if c.not_null {
                            detail.push_str(" NOT NULL");
                        }
                        if c.primary_key {
                            detail.push_str(" PRIMARY KEY");
                        }
                        node(SchemaNodeKind::Column, c.name, Some(detail), false)
                    })
                    .collect();
                nodes.extend(indexes.into_iter().map(|Relation(name, definition)| {
                    node(SchemaNodeKind::Index, name, Some(definition), false)
                }));
                nodes.extend(foreign_keys.into_iter().map(|Relation(name, definition)| {
                    node(SchemaNodeKind::ForeignKey, name, Some(definition), false)
                }));
                Ok(nodes)
            }
            _ => Ok(Vec::new()),
        }
    }

    async fn ping(&mut self) -> Result<(), DbError> {
        self.client
            .simple_query("SELECT 1")
            .await
            .map(drop)
            .map_err(|err| map_error(&err, self.credentials.password()))
    }
}

fn parse_zone(name: Option<&str>) -> TimeZone {
    let Some(name) = name else {
        return TimeZone::UTC;
    };
    TimeZone::get(name)
        .or_else(|_| TimeZone::posix(name))
        .or_else(|_| TimeZone::posix(&format!("UTC{name}")))
        .unwrap_or(TimeZone::UTC)
}

fn with_zone(value: CellValue, zone: &TimeZone) -> CellValue {
    use dbcore_domain::time::UtcOffset;
    match value {
        CellValue::TimestampTz(instant) => {
            let offset =
                jiff::Timestamp::new(instant.unix_timestamp(), instant.nanosecond() as i32)
                    .ok()
                    .and_then(|instant| {
                        UtcOffset::from_whole_seconds(zone.to_offset(instant).seconds()).ok()
                    });
            CellValue::TimestampTz(
                offset
                    .and_then(|offset| instant.checked_to_offset(offset))
                    .unwrap_or(instant),
            )
        }
        CellValue::Array(values) => CellValue::Array(
            values
                .into_iter()
                .map(|value| with_zone(value, zone))
                .collect(),
        ),
        value => value,
    }
}

fn node(
    kind: SchemaNodeKind,
    name: String,
    detail: Option<String>,
    has_children: bool,
) -> SchemaNode {
    SchemaNode {
        kind,
        name,
        detail,
        has_children,
    }
}

struct Named(String);

impl TryFrom<&tokio_postgres::Row> for Named {
    type Error = tokio_postgres::Error;

    fn try_from(row: &tokio_postgres::Row) -> Result<Self, Self::Error> {
        Ok(Self(row.try_get(0)?))
    }
}

struct Relation(String, String);

impl TryFrom<&tokio_postgres::Row> for Relation {
    type Error = tokio_postgres::Error;

    fn try_from(row: &tokio_postgres::Row) -> Result<Self, Self::Error> {
        Ok(Self(row.try_get(0)?, row.try_get(1)?))
    }
}

struct ColumnRow {
    name: String,
    type_name: String,
    not_null: bool,
    primary_key: bool,
}

impl TryFrom<&tokio_postgres::Row> for ColumnRow {
    type Error = tokio_postgres::Error;

    fn try_from(row: &tokio_postgres::Row) -> Result<Self, Self::Error> {
        Ok(Self {
            name: row.try_get(0)?,
            type_name: row.try_get(1)?,
            not_null: row.try_get(2)?,
            primary_key: row.try_get(3)?,
        })
    }
}

/// The raw binary bytes of any value; [`binary_value`] decodes them.
struct Raw<'a>(&'a [u8]);

impl<'a> FromSql<'a> for Raw<'a> {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(raw))
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }
}

/// Cancels the statement running on the session's backend.
///
/// PostgreSQL cancels whatever the backend runs when the request arrives, so
/// the handle sends at most once and only while its statement is armed.
struct PostgresCancelHandle {
    token: CancelToken,
    tls: RustlsConnect,
    armed: AtomicBool,
    sent: AtomicBool,
}

impl PostgresCancelHandle {
    fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl CancelHandle for PostgresCancelHandle {
    async fn cancel(&self) -> Result<(), DbError> {
        if !self.armed.load(Ordering::SeqCst) || self.sent.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.token
            .cancel_query(self.tls.clone())
            .await
            .map_err(|err| map_error(&err, None))
    }
}
