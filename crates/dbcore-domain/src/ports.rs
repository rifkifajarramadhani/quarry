//! Ports that drivers implement and the engine consumes.

use std::sync::Arc;

use async_trait::async_trait;

use crate::{
    Capabilities, ColumnMeta, ConnectConfig, Credentials, DbError, DriverKind, ExecSummary,
    IntrospectQuery, Notice, ParameterizedStatement, ResultRow, SchemaNode, SinkError, Statement,
    TableDescription,
};

/// A database engine adapter. Registered once per process.
#[async_trait]
pub trait DatabaseDriver: Send + Sync + 'static {
    fn kind(&self) -> DriverKind;

    fn capabilities(&self) -> Capabilities;

    /// Opens a connection. `credentials` must never be logged.
    async fn connect(
        &self,
        config: &ConnectConfig,
        credentials: Credentials,
    ) -> Result<Box<dyn DbConnection>, DbError>;
}

/// One open connection, owned by exactly one session actor.
#[async_trait]
pub trait DbConnection: Send + std::fmt::Debug {
    /// Prepares cancellation for the next statement. Acquire one handle per
    /// execution so a cancel remains scoped to that statement.
    fn cancel_handle(&mut self) -> Arc<dyn CancelHandle>;

    /// Reports native transaction state when available. A driver may need to
    /// check the server after a statement error resets the protocol status.
    async fn is_transaction_open(&mut self) -> Result<Option<bool>, DbError> {
        Ok(None)
    }

    /// Reads the query connection's effective schema order when supported.
    async fn schema_search_path(&mut self) -> Result<Vec<String>, DbError> {
        Ok(Vec::new())
    }

    /// The server version string, for display.
    fn server_version(&self) -> String;

    /// Whether this connection is currently encrypted with TLS.
    fn is_tls_active(&self) -> bool {
        false
    }

    /// Runs one statement and streams rows into `sink`.
    ///
    /// The driver must call [`RowSink::columns`] before any row when the
    /// statement returns rows. When the sink returns an error, the driver
    /// stops reading promptly, releases the statement, and returns an error
    /// built from the [`SinkError`]. The sink's owner decides the outcome.
    async fn execute_query(
        &mut self,
        statement: &Statement,
        sink: &mut dyn RowSink,
    ) -> Result<ExecSummary, DbError>;

    async fn introspect(&mut self, query: IntrospectQuery) -> Result<Vec<SchemaNode>, DbError>;

    /// Loads detailed column, key, index, foreign-key, constraint, and DDL
    /// metadata for a single table or view.
    async fn describe_table(&mut self, path: &[String]) -> Result<TableDescription, DbError> {
        let _ = path;
        Err(DbError::new(
            crate::ErrorCode::Internal,
            "table description is not supported by this driver",
        ))
    }

    /// Executes a single parameterized DML statement and returns the number
    /// of rows it matched. Drivers whose servers report only changed rows
    /// (MySQL without `CLIENT_FOUND_ROWS`) must report matched rows instead,
    /// so rewriting a value with itself still counts.
    async fn execute_parameterized(
        &mut self,
        statement: &ParameterizedStatement,
    ) -> Result<u64, DbError> {
        let _ = statement;
        Err(DbError::new(
            crate::ErrorCode::Internal,
            "parameterized DML execution is not supported by this driver",
        ))
    }

    async fn ping(&mut self) -> Result<(), DbError>;
}

/// Stops server-side work for the prepared or running statement.
///
/// Implementations must be safe to call repeatedly and when nothing runs.
#[async_trait]
pub trait CancelHandle: Send + Sync {
    async fn cancel(&self) -> Result<(), DbError>;
}

/// Receives a statement's columns and rows. Being `async`, it applies
/// backpressure: a slow consumer slows the database read.
#[async_trait]
pub trait RowSink: Send {
    async fn columns(&mut self, columns: Vec<ColumnMeta>) -> Result<(), SinkError>;

    /// Returns an error to tell the driver to stop reading.
    async fn row(&mut self, row: ResultRow) -> Result<(), SinkError>;

    /// Records a server notice raised while the statement ran. Sinks that do
    /// not report notices ignore them.
    fn notice(&mut self, notice: Notice) {
        let _ = notice;
    }
}
