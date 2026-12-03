//! Dialect-aware SQL statement splitting and classification.
//!
//! The splitter is a lexer: it understands strings, comments, and each
//! dialect's quoting and body rules, and never fails on vendor syntax.
//! Classification uses `sqlparser` on a best-effort basis and falls back to
//! `Unknown`.

mod browse;
mod classify;
mod ddl;
mod dml;
pub mod editor;
pub mod offsets;
mod split;

pub use browse::{
    BrowseFilter, BrowseFilterOp, BrowseSort, BrowseTableSpec, DEFAULT_BROWSE_LIMIT,
    MAX_BROWSE_LIMIT, build_browse_table_sql, quote_ident, quote_literal, quote_relation_path,
};
pub use classify::{StatementKind, classify, is_destructive};
pub use ddl::{
    AlterTableChange, DdlColumn, DdlForeignKey, DdlIndex, DdlOperationSpec, DdlPlan, plan_ddl,
};
pub use dml::{
    PlannedDmlStatement, SqlValue, TableEditOperation, TableEditsPlan, plan_table_edits,
};
pub use split::{Dialect, StatementSpan, split_statements, statement_at};
