//! Quarry domain: entities, value model, errors, and driver ports.
//!
//! This crate performs no I/O and depends on no runtime, driver, or transport.
//! Drivers implement its ports; the engine consumes them.

mod config;
mod error;
mod model;
mod ports;
mod value;

pub use config::{
    ConnectConfig, Credentials, DriverKind, NetworkConfig, SqliteConfig, TlsConfig, TlsMode,
};
pub use error::{DbError, ErrorCode, SinkError};
pub use model::{
    Capabilities, ColumnMeta, ExecSummary, IntrospectQuery, Notice, NoticeSeverity,
    ParameterizedStatement, SchemaNode, SchemaNodeKind, Statement, TableColumnInfo,
    TableConstraintInfo, TableDescription, TableForeignKeyInfo, TableIndexInfo,
};
pub use ports::{CancelHandle, DatabaseDriver, DbConnection, RowSink};
pub use secrecy::SecretString;
pub use value::{CellValue, OtherValue, ResultRow};

/// Re-exported so drivers and the protocol map temporal and UUID values with
/// the same versions as the domain.
pub use time;
pub use uuid;
