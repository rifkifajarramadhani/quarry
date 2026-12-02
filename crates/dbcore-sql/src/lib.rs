//! Dialect-aware SQL statement splitting and classification.
//!
//! The splitter is a lexer: it understands strings, comments, and each
//! dialect's quoting and body rules, and never fails on vendor syntax.
//! Classification uses `sqlparser` on a best-effort basis and falls back to
//! `Unknown`.

mod classify;
pub mod editor;
pub mod offsets;
mod split;

pub use classify::{StatementKind, classify, is_destructive};
pub use split::{Dialect, StatementSpan, split_statements, statement_at};
