//! Statements, column metadata, execution summaries, and schema nodes.

use std::sync::Arc;

/// One statement to execute, exactly as the user wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    pub sql: String,
}

impl Statement {
    #[must_use]
    pub fn new(sql: impl Into<String>) -> Self {
        Self { sql: sql.into() }
    }
}

/// Metadata for one result column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMeta {
    pub name: String,
    /// The engine's type name (for SQLite, the declared column type).
    pub type_name: Option<String>,
    pub nullable: Option<bool>,
    /// Whether the column belongs to the source table's primary key.
    /// Reserved for grid editing; drivers leave it `None` until then.
    pub is_primary_key: Option<bool>,
}

impl ColumnMeta {
    #[must_use]
    pub fn new(name: impl Into<String>, type_name: Option<String>) -> Self {
        Self {
            name: name.into(),
            type_name,
            nullable: None,
            is_primary_key: None,
        }
    }
}

/// What a driver reports after a statement completes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecSummary {
    /// Rows the driver handed to the sink.
    pub rows_returned: u64,
    /// Rows changed by DML, when the engine reports it.
    pub rows_affected: Option<u64>,
    /// `true` when the statement produced a result set (even an empty one).
    pub returns_rows: bool,
}

/// What an engine supports, so the UI can hide unsupported actions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // Independent feature flags, not a state machine.
pub struct Capabilities {
    pub cancel: bool,
    pub transactions: bool,
    pub schemas: bool,
    pub introspection: bool,
    /// Grid data editing. Reserved for a later phase; always `false` today.
    pub editable: bool,
}

/// Kinds of node in the schema tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaNodeKind {
    Database,
    Schema,
    Table,
    View,
    Column,
    Index,
    ForeignKey,
    Trigger,
}

/// One node in the schema tree, loaded one level at a time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaNode {
    pub kind: SchemaNodeKind,
    pub name: String,
    /// Extra display detail, such as a column type.
    pub detail: Option<String>,
    pub has_children: bool,
}

/// Catalog metadata to read on the session's metadata connection.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum IntrospectQuery {
    /// Which level of the schema tree to load. An empty path is the root.
    Path(Vec<String>),
    /// Resolve an unqualified name using the query connection's schema order.
    RelationInSearchPath {
        name: String,
        schemas: Arc<[String]>,
    },
}

impl Default for IntrospectQuery {
    fn default() -> Self {
        Self::Path(Vec::new())
    }
}

/// How serious a server notice is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeSeverity {
    Info,
    Warning,
}

/// A message the server sent alongside a statement, such as a PostgreSQL
/// `NOTICE` or a MySQL warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub severity: NoticeSeverity,
    pub message: String,
    pub sqlstate: Option<String>,
}

impl Notice {
    #[must_use]
    pub fn new(severity: NoticeSeverity, message: impl Into<String>) -> Self {
        Self {
            severity,
            message: message.into(),
            sqlstate: None,
        }
    }
}

/// A statement paired with typed parameters for safe DML execution.
#[derive(Debug, Clone, PartialEq)]
pub struct ParameterizedStatement {
    pub sql: String,
    pub params: Vec<crate::CellValue>,
    /// The exact number of rows the statement must match. A primary-key
    /// keyed `UPDATE` or `DELETE` expects one; any other count means the row
    /// changed or vanished since it was read, and the batch rolls back.
    pub expected_rows: Option<u64>,
}

/// Detailed metadata for one column of a table or view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableColumnInfo {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default_value: Option<String>,
    pub is_primary_key: bool,
    pub is_auto_increment: bool,
    pub comment: Option<String>,
}

/// Detailed metadata for one index on a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableIndexInfo {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub primary: bool,
}

/// Detailed metadata for one foreign key constraint on a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableForeignKeyInfo {
    pub name: String,
    pub columns: Vec<String>,
    pub referenced_table: String,
    pub referenced_columns: Vec<String>,
    pub on_update: Option<String>,
    pub on_delete: Option<String>,
}

/// A named constraint (CHECK, UNIQUE, PRIMARY KEY, etc.) on a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableConstraintInfo {
    pub name: String,
    pub kind: String,
    pub definition: Option<String>,
}

/// Full structural description of a table or view, fetched on the metadata connection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableDescription {
    pub schema: Option<String>,
    pub name: String,
    pub is_view: bool,
    pub columns: Vec<TableColumnInfo>,
    pub primary_key: Vec<String>,
    pub indexes: Vec<TableIndexInfo>,
    pub foreign_keys: Vec<TableForeignKeyInfo>,
    pub constraints: Vec<TableConstraintInfo>,
    pub comment: Option<String>,
    pub ddl: String,
}
