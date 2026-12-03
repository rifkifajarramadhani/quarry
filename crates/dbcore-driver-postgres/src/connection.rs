//! One PostgreSQL session.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use dbcore_domain::{
    CancelHandle, CellValue, ColumnMeta, Credentials, DbConnection, DbError, ErrorCode,
    ExecSummary, IntrospectQuery, Notice, NoticeSeverity, ParameterizedStatement, ResultRow,
    RowSink, SchemaNode, SchemaNodeKind, SinkError, Statement, TableColumnInfo,
    TableConstraintInfo, TableDescription, TableForeignKeyInfo, TableIndexInfo,
};
use futures::{StreamExt as _, pin_mut};
use jiff::tz::{Offset, TimeZone};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_postgres::types::{FromSql, Kind, ToSql, Type};
use tokio_postgres::{AsyncMessage, CancelToken, Client, SimpleQueryMessage};

use crate::decode::{binary_value, is_binary_supported, text_value};
use crate::error::{map_error, redact};
use crate::tls::RustlsConnect;

/// Notices buffered between statements; a flood beyond this is counted and
/// dropped instead of growing memory.
const NOTICE_BUFFER: usize = 1000;
const CANCEL_TIMEOUT: Duration = Duration::from_secs(15);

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
    pub(crate) async fn set_read_only(&self) -> Result<(), DbError> {
        self.client
            .batch_execute("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY")
            .await
            .map_err(|err| map_error(&err, self.credentials.password()))
    }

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
        // PostgreSQL sends `server_version` during startup; reading it here
        // saves a round trip on every session and metadata connection.
        let startup_version = connection.parameter("server_version").map(str::to_owned);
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
                        let is_warning = matches!(
                            notice.parsed_severity(),
                            Some(tokio_postgres::error::Severity::Warning)
                        ) || notice.severity() == "WARNING";
                        let notice = Notice {
                            severity: if is_warning {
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

        let version = match startup_version {
            Some(version) => version,
            None => match client.simple_query("SHOW server_version").await {
                Ok(messages) => messages
                    .into_iter()
                    .find_map(|message| match message {
                        SimpleQueryMessage::Row(row) => row.get(0).map(str::to_owned),
                        _ => None,
                    })
                    .unwrap_or_default(),
                Err(err) => {
                    driver_task.abort();
                    return Err(map_error(&err, credentials.password()));
                }
            },
        };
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
            executing: AtomicBool::new(false),
            requested: AtomicBool::new(false),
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
        if cancel.is_requested() {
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
            // Fall back to the simple protocol only when PostgreSQL refuses
            // to prepare the statement itself (e.g. multi-command text or
            // unpreparable utility commands). Re-running ordinary SQL errors
            // inside an explicit transaction would overwrite the real error
            // with 25P02 ("current transaction is aborted").
            Err(err) if is_unpreparable(&err) => self.run_simple(sql, None, sink, cancel).await,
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
        if cancel.is_requested() {
            return Err(DbError::cancelled());
        }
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
        // Snapshot the session timezone once when any column can hold a
        // timestamptz value instead of locking the RwLock on every row.
        let zone = types.iter().any(has_timestamptz).then(|| {
            self.time_zone
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        });
        cancel.executing.store(true, Ordering::SeqCst);
        if cancel.is_requested() {
            return Err(DbError::cancelled());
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
            let values: ResultRow = (0..types.len())
                .map(|i| match row.try_get::<_, Option<Raw<'_>>>(i) {
                    Ok(raw) => {
                        let decoded = binary_value(&types[i], raw.map(|r| r.0));
                        match &zone {
                            Some(zone) => with_zone(decoded, zone),
                            None => decoded,
                        }
                    }
                    Err(_) => CellValue::Null,
                })
                .collect();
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
        cancel.executing.store(true, Ordering::SeqCst);
        if cancel.is_requested() {
            return Err(DbError::cancelled());
        }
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

    fn is_tls_active(&self) -> bool {
        self.tls.is_tls_active()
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

    async fn schema_search_path(&mut self) -> Result<Vec<String>, DbError> {
        self.client
            .query_one("SELECT pg_catalog.current_schemas(true)::text[]", &[])
            .await
            .and_then(|row| row.try_get(0))
            .map_err(|err| map_error(&err, self.credentials.password()))
    }

    async fn introspect(&mut self, query: IntrospectQuery) -> Result<Vec<SchemaNode>, DbError> {
        let path = match query {
            IntrospectQuery::Path(path) => path,
            IntrospectQuery::RelationInSearchPath { name, schemas } => {
                let rows: Vec<Named> = self
                    .rows(
                        "SELECT ns.nspname::text \
                     FROM pg_catalog.unnest($1::text[]) WITH ORDINALITY AS scope(name, position) \
                     JOIN pg_catalog.pg_namespace ns ON ns.nspname = scope.name \
                     JOIN pg_catalog.pg_class c ON c.relnamespace = ns.oid \
                     WHERE c.relname = $2 ORDER BY scope.position LIMIT 1",
                        &[&schemas.as_ref(), &name],
                    )
                    .await?;
                let Some(Named(schema)) = rows.into_iter().next() else {
                    return Ok(Vec::new());
                };
                vec![schema, name]
            }
        };
        match path.as_slice() {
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

    async fn describe_table(&mut self, path: &[String]) -> Result<TableDescription, DbError> {
        let (schema, table) = match path {
            [_, schema, table] | [schema, table] => (schema.as_str(), table.as_str()),
            [table] => ("public", table.as_str()),
            _ => {
                return Err(DbError::new(
                    ErrorCode::SqlError,
                    "expected a PostgreSQL table path",
                ));
            }
        };
        let rel_row = self
            .client
            .query_opt(
                "SELECT c.relkind::text, pg_catalog.obj_description(c.oid, 'pg_class') \
                 FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relname = $2",
                &[&schema, &table],
            )
            .await
            .map_err(|err| map_error(&err, self.credentials.password()))?
            .ok_or_else(|| {
                DbError::new(
                    ErrorCode::SqlError,
                    format!("relation {schema}.{table} does not exist"),
                )
            })?;
        let relkind: String = rel_row.get(0);
        let comment: Option<String> = rel_row.get(1);
        let is_view = matches!(relkind.as_str(), "v" | "m");

        let col_rows = self
            .client
            .query(
                "SELECT a.attname::text, \
                        pg_catalog.format_type(a.atttypid, a.atttypmod), \
                        NOT a.attnotnull, \
                        pg_catalog.pg_get_expr(ad.adbin, ad.adrelid), \
                        COALESCE(a.attnum = ANY(pk.conkey), false), \
                        (a.attidentity <> '' OR COALESCE(pg_catalog.pg_get_expr(ad.adbin, ad.adrelid), '') LIKE 'nextval(%'), \
                        pg_catalog.col_description(c.oid, a.attnum) \
                 FROM pg_catalog.pg_attribute a \
                 JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 LEFT JOIN pg_catalog.pg_attrdef ad ON ad.adrelid = c.oid AND ad.adnum = a.attnum \
                 LEFT JOIN pg_catalog.pg_constraint pk ON pk.conrelid = c.oid AND pk.contype = 'p' \
                 WHERE n.nspname = $1 AND c.relname = $2 \
                   AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY a.attnum",
                &[&schema, &table],
            )
            .await
            .map_err(|err| map_error(&err, self.credentials.password()))?;
        let columns: Vec<TableColumnInfo> = col_rows
            .into_iter()
            .map(|row| TableColumnInfo {
                name: row.get(0),
                data_type: row.get(1),
                nullable: row.get(2),
                default_value: row.get(3),
                is_primary_key: row.get(4),
                is_auto_increment: row.get(5),
                comment: row.get(6),
            })
            .collect();

        let pk_rows = self
            .client
            .query(
                "SELECT a.attname::text \
                 FROM pg_catalog.pg_constraint con \
                 JOIN pg_catalog.pg_class c ON c.oid = con.conrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 JOIN unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord) ON true \
                 JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.attnum \
                 WHERE con.contype = 'p' AND n.nspname = $1 AND c.relname = $2 \
                 ORDER BY k.ord",
                &[&schema, &table],
            )
            .await
            .map_err(|err| map_error(&err, self.credentials.password()))?;
        let primary_key: Vec<String> = pk_rows.into_iter().map(|r| r.get(0)).collect();

        let idx_rows = self
            .client
            .query(
                "SELECT i.relname::text, x.indisunique, x.indisprimary, \
                        ARRAY( \
                          SELECT pg_catalog.pg_get_indexdef(x.indexrelid, k, true) \
                          FROM generate_series(1, x.indnkeyatts) AS k \
                        )::text[] \
                 FROM pg_catalog.pg_index x \
                 JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid \
                 JOIN pg_catalog.pg_class c ON c.oid = x.indrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relname = $2 \
                 ORDER BY i.relname",
                &[&schema, &table],
            )
            .await
            .map_err(|err| map_error(&err, self.credentials.password()))?;
        let indexes: Vec<TableIndexInfo> = idx_rows
            .into_iter()
            .map(|r| TableIndexInfo {
                name: r.get(0),
                unique: r.get(1),
                primary: r.get(2),
                columns: r.get(3),
            })
            .collect();

        let fk_rows = self
            .client
            .query(
                "SELECT con.conname::text, \
                        ARRAY(SELECT a.attname::text FROM unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord) \
                              JOIN pg_catalog.pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum ORDER BY k.ord)::text[], \
                        rn.nspname::text || '.' || rc.relname::text, \
                        ARRAY(SELECT a.attname::text FROM unnest(con.confkey) WITH ORDINALITY AS k(attnum, ord) \
                              JOIN pg_catalog.pg_attribute a ON a.attrelid = con.confrelid AND a.attnum = k.attnum ORDER BY k.ord)::text[], \
                        con.confupdtype::text, \
                        con.confdeltype::text \
                 FROM pg_catalog.pg_constraint con \
                 JOIN pg_catalog.pg_class c ON c.oid = con.conrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 JOIN pg_catalog.pg_class rc ON rc.oid = con.confrelid \
                 JOIN pg_catalog.pg_namespace rn ON rn.oid = rc.relnamespace \
                 WHERE con.contype = 'f' AND n.nspname = $1 AND c.relname = $2 \
                 ORDER BY con.conname",
                &[&schema, &table],
            )
            .await
            .map_err(|err| map_error(&err, self.credentials.password()))?;
        let foreign_keys: Vec<TableForeignKeyInfo> = fk_rows
            .into_iter()
            .map(|r| {
                let map_action = |code: String| match code.as_str() {
                    "c" => Some("CASCADE".into()),
                    "r" => Some("RESTRICT".into()),
                    "n" => Some("SET NULL".into()),
                    "d" => Some("SET DEFAULT".into()),
                    _ => Some("NO ACTION".into()),
                };
                TableForeignKeyInfo {
                    name: r.get(0),
                    columns: r.get(1),
                    referenced_table: r.get(2),
                    referenced_columns: r.get(3),
                    on_update: map_action(r.get(4)),
                    on_delete: map_action(r.get(5)),
                }
            })
            .collect();

        let con_rows = self
            .client
            .query(
                "SELECT con.conname::text, con.contype::text, pg_catalog.pg_get_constraintdef(con.oid) \
                 FROM pg_catalog.pg_constraint con \
                 JOIN pg_catalog.pg_class c ON c.oid = con.conrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relname = $2 \
                 ORDER BY con.conname",
                &[&schema, &table],
            )
            .await
            .map_err(|err| map_error(&err, self.credentials.password()))?;
        let constraints: Vec<TableConstraintInfo> = con_rows
            .into_iter()
            .map(|r| {
                let kind_code: String = r.get(1);
                let kind = match kind_code.as_str() {
                    "p" => "PRIMARY KEY",
                    "u" => "UNIQUE",
                    "f" => "FOREIGN KEY",
                    "c" => "CHECK",
                    "x" => "EXCLUSION",
                    _ => "CONSTRAINT",
                };
                TableConstraintInfo {
                    name: r.get(0),
                    kind: kind.into(),
                    definition: r.get(2),
                }
            })
            .collect();

        let ddl = if is_view {
            let view_def: Option<String> = self
                .client
                .query_opt(
                    "SELECT pg_catalog.pg_get_viewdef(c.oid, true) \
                     FROM pg_catalog.pg_class c \
                     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                     WHERE n.nspname = $1 AND c.relname = $2",
                    &[&schema, &table],
                )
                .await
                .map_err(|err| map_error(&err, self.credentials.password()))?
                .and_then(|r| r.get(0));
            format!(
                "CREATE OR REPLACE VIEW \"{}\".\"{}\" AS\n{}",
                schema.replace('"', "\"\""),
                table.replace('"', "\"\""),
                view_def.unwrap_or_default().trim()
            )
        } else {
            render_postgres_create_table(schema, table, &columns, &primary_key, &foreign_keys)
        };

        Ok(TableDescription {
            schema: Some(schema.to_owned()),
            name: table.to_owned(),
            is_view,
            columns,
            primary_key,
            indexes,
            foreign_keys,
            constraints,
            comment,
            ddl,
        })
    }

    async fn execute_parameterized(
        &mut self,
        statement: &ParameterizedStatement,
    ) -> Result<u64, DbError> {
        let owned: Vec<PgBindValue> = statement.params.iter().map(PgBindValue::from).collect();
        let refs: Vec<&(dyn ToSql + Sync)> = owned.iter().map(PgBindValue::as_to_sql).collect();
        self.client
            .execute(&statement.sql, &refs)
            .await
            .map_err(|err| map_error(&err, self.credentials.password()))
    }
}

enum PgBindValue {
    Text(Option<String>),
    Bytes(Option<Vec<u8>>),
}

impl From<&CellValue> for PgBindValue {
    fn from(value: &CellValue) -> Self {
        match value {
            CellValue::Null => Self::Text(None),
            CellValue::Bytes(bytes) => Self::Bytes(Some(bytes.clone())),
            CellValue::Bool(b) => Self::Text(Some(if *b { "true" } else { "false" }.into())),
            CellValue::Int(i) => Self::Text(Some(i.to_string())),
            CellValue::Float(f) => Self::Text(Some(f.to_string())),
            CellValue::Decimal(s) | CellValue::Text(s) | CellValue::Json(s) => {
                Self::Text(Some(s.clone()))
            }
            CellValue::Uuid(u) => Self::Text(Some(u.hyphenated().to_string())),
            CellValue::Date(d) => Self::Text(Some(d.to_string())),
            CellValue::Time(t) => Self::Text(Some(t.to_string())),
            CellValue::Timestamp(ts) => Self::Text(Some(ts.to_string())),
            CellValue::TimestampTz(ts) => Self::Text(Some(ts.to_string())),
            CellValue::Array(_) => Self::Text(Some(format!("{value:?}"))),
            CellValue::Other(o) => Self::Text(Some(o.text.clone())),
        }
    }
}

impl PgBindValue {
    fn as_to_sql(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::Text(v) => v,
            Self::Bytes(v) => v,
        }
    }
}

fn render_postgres_create_table(
    schema: &str,
    table: &str,
    columns: &[TableColumnInfo],
    primary_key: &[String],
    foreign_keys: &[TableForeignKeyInfo],
) -> String {
    let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let mut lines: Vec<String> = columns
        .iter()
        .map(|col| {
            let mut line = format!("    {} {}", q(&col.name), col.data_type);
            if !col.nullable {
                line.push_str(" NOT NULL");
            }
            if let Some(default) = &col.default_value {
                line.push_str(&format!(" DEFAULT {default}"));
            }
            line
        })
        .collect();
    if !primary_key.is_empty() {
        let cols: Vec<String> = primary_key.iter().map(|c| q(c)).collect();
        lines.push(format!("    PRIMARY KEY ({})", cols.join(", ")));
    }
    for fk in foreign_keys {
        let from: Vec<String> = fk.columns.iter().map(|c| q(c)).collect();
        let to: Vec<String> = fk.referenced_columns.iter().map(|c| q(c)).collect();
        let mut line = format!(
            "    CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
            q(&fk.name),
            from.join(", "),
            fk.referenced_table,
            to.join(", ")
        );
        if let Some(on_update) = &fk.on_update {
            line.push_str(&format!(" ON UPDATE {on_update}"));
        }
        if let Some(on_delete) = &fk.on_delete {
            line.push_str(&format!(" ON DELETE {on_delete}"));
        }
        lines.push(line);
    }
    format!(
        "CREATE TABLE {}.{} (\n{}\n);",
        q(schema),
        q(table),
        lines.join(",\n")
    )
}

fn is_unpreparable(err: &tokio_postgres::Error) -> bool {
    let Some(db) = err.as_db_error() else {
        return false;
    };
    match db.code().code() {
        // Unpreparable utility / feature commands.
        "0A000" => true,
        // Multi-command text: "cannot insert multiple commands into a prepared statement".
        "42601" => db.message().contains("multiple commands"),
        _ => false,
    }
}

fn has_timestamptz(ty: &Type) -> bool {
    match ty.kind() {
        Kind::Array(elem) | Kind::Domain(elem) => has_timestamptz(elem),
        _ => *ty == Type::TIMESTAMPTZ,
    }
}

fn parse_zone(name: Option<&str>) -> TimeZone {
    let Some(name) = name else {
        return TimeZone::UTC;
    };
    if let Ok(zone) = TimeZone::get(name) {
        return zone;
    }
    if let Some(offset) = parse_iso_offset(name) {
        return TimeZone::fixed(offset);
    }
    TimeZone::posix(name).unwrap_or(TimeZone::UTC)
}

/// Parses ISO-8601 numeric offsets reported by PostgreSQL (`+07:00`, `-05:30`,
/// `07:00:00`, `+07`) without inverting the sign as POSIX `UTC+07` would.
fn parse_iso_offset(name: &str) -> Option<Offset> {
    let (sign, rest) = if let Some(rest) = name.strip_prefix('+') {
        (1_i32, rest)
    } else if let Some(rest) = name.strip_prefix('-') {
        (-1_i32, rest)
    } else if name.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        (1_i32, name)
    } else {
        return None;
    };
    let mut parts = rest.split(':');
    let hours: i32 = parts.next()?.parse().ok()?;
    let minutes: i32 = match parts.next() {
        Some(m) => m.parse().ok()?,
        None => 0,
    };
    let seconds: i32 = match parts.next() {
        Some(s) => s.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() || hours > 23 || minutes > 59 || seconds > 59 {
        return None;
    }
    Offset::from_seconds(sign * (hours * 3600 + minutes * 60 + seconds)).ok()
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
/// the handle sends at most once while executing and only while its statement
/// is armed.
struct PostgresCancelHandle {
    token: CancelToken,
    tls: RustlsConnect,
    armed: AtomicBool,
    executing: AtomicBool,
    requested: AtomicBool,
    sent: AtomicBool,
}

impl PostgresCancelHandle {
    fn is_requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
        self.executing.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl CancelHandle for PostgresCancelHandle {
    async fn cancel(&self) -> Result<(), DbError> {
        self.requested.store(true, Ordering::SeqCst);
        if !self.armed.load(Ordering::SeqCst) {
            return Ok(());
        }
        // Only permanently consume `sent` once the statement has entered
        // `query_raw` / `simple_query_raw`. If cancel arrived during `prepare`,
        // the pre-execution check aborts before starting; sending a packet now
        // still unblocks a slow `prepare` without disabling later cancels.
        if self.executing.load(Ordering::SeqCst) && self.sent.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        tokio::time::timeout(CANCEL_TIMEOUT, self.token.cancel_query(self.tls.clone()))
            .await
            .map_err(|_| DbError::new(ErrorCode::Timeout, "PostgreSQL cancellation timed out"))?
            .map_err(|err| map_error(&err, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iso_and_iana_session_time_zones_without_sign_inversion() {
        let now = jiff::Timestamp::UNIX_EPOCH;
        assert_eq!(
            parse_zone(Some("+07:00")).to_offset(now).seconds(),
            7 * 3600
        );
        assert_eq!(
            parse_zone(Some("-05:30")).to_offset(now).seconds(),
            -(5 * 3600 + 30 * 60)
        );
        assert_eq!(
            parse_zone(Some("07:00:00")).to_offset(now).seconds(),
            7 * 3600
        );
        assert_eq!(parse_zone(Some("UTC")).to_offset(now).seconds(), 0);
        assert_eq!(
            parse_zone(Some("Asia/Jakarta")).to_offset(now).seconds(),
            7 * 3600
        );
    }
}
