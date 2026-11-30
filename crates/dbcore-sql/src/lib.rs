//! Dialect-aware SQL statement splitting and classification.
//!
//! Phase 0 ships a lexer for SQLite that resolves the statement under the
//! cursor and counts statements in a selection. Multi-dialect splitting and
//! classification arrive in Phase 1.

pub mod offsets;
mod split;

pub use split::{StatementSpan, split_statements, statement_at};
