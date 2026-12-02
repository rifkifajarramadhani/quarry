//! Best-effort statement classification with `sqlparser`.
//!
//! Classification labels statements and supports pre-execution safety prompts.

use std::panic::{AssertUnwindSafe, catch_unwind};

use sqlparser::ast::{Expr, Query, SetExpr, Statement, Value};
use sqlparser::dialect::{
    Dialect as ParserDialect, MsSqlDialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect,
};
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer};

use crate::Dialect;

/// What kind of statement a piece of SQL is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatementKind {
    /// A query that returns rows.
    Select,
    /// Data changes: `INSERT`, `UPDATE`, `DELETE`, `MERGE`, `COPY`.
    Dml,
    /// Schema changes: `CREATE`, `ALTER`, `DROP`, `TRUNCATE`, and friends.
    Ddl,
    /// Transaction control: `BEGIN`, `COMMIT`, `ROLLBACK`, savepoints.
    Tx,
    /// Anything else, or SQL the parser cannot read.
    Unknown,
}

impl StatementKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Select => "select",
            Self::Dml => "dml",
            Self::Ddl => "ddl",
            Self::Tx => "tx",
            Self::Unknown => "unknown",
        }
    }
}

/// Classifies one statement. Returns `Unknown` unless the text parses as
/// exactly one statement.
#[must_use]
pub fn classify(sql: &str, dialect: Dialect) -> StatementKind {
    parse_statement(sql, dialect)
        .as_ref()
        .map_or(StatementKind::Unknown, kind_of)
}

pub fn parser_dialect(dialect: Dialect) -> &'static dyn ParserDialect {
    match dialect {
        Dialect::Sqlite => &SQLiteDialect {},
        Dialect::Postgres => &PostgreSqlDialect {},
        Dialect::Mysql => &MySqlDialect {},
        Dialect::Mssql => &MsSqlDialect {},
    }
}

pub fn parse_statement(sql: &str, dialect: Dialect) -> Option<Statement> {
    let parsed = catch_unwind(AssertUnwindSafe(|| {
        Parser::parse_sql(parser_dialect(dialect), sql)
    }));
    match parsed {
        Ok(Ok(mut statements)) if statements.len() == 1 => statements.pop(),
        _ => None,
    }
}

/// The fallback errs toward a prompt for unparsed writes and MySQL executable
/// comments. A string, quoted identifier, or nested WHERE never clears a warning.
#[must_use]
pub fn is_destructive(sql: &str, dialect: Dialect) -> bool {
    if dialect == Dialect::Mysql && (sql.contains("/*!") || sql.contains("/*M!")) {
        return true;
    }
    let Ok(tokens) = Tokenizer::new(parser_dialect(dialect), sql).tokenize() else {
        return true;
    };
    let mut depth = 0usize;
    for token in &tokens {
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Word(word) if depth == 0 && word.quote_style.is_none() => {
                match word.value.to_ascii_uppercase().as_str() {
                    "DROP" | "ALTER" | "TRUNCATE" => return true,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    parse_statement(sql, dialect).as_ref().map_or_else(
        || {
            tokens.iter().any(|token| {
                matches!(token, Token::Word(word) if word.quote_style.is_none()
            && ["UPDATE", "DELETE"].iter().any(|v| word.value.eq_ignore_ascii_case(v)))
            })
        },
        destructive_statement,
    )
}

fn destructive_statement(statement: &Statement) -> bool {
    match statement {
        Statement::Update(update) => update.selection.is_none(),
        Statement::Delete(delete) => delete.selection.is_none(),
        Statement::Query(query) => destructive_query(query),
        Statement::Explain {
            statement,
            analyze,
            options,
            ..
        } => {
            (*analyze
                || options.iter().flatten().any(|option| {
                    option.name.value.eq_ignore_ascii_case("analyze")
                        && !option.arg.as_ref().is_some_and(is_disabled_option)
                }))
                && destructive_statement(statement)
        }
        _ => false,
    }
}

fn is_disabled_option(argument: &Expr) -> bool {
    let value = match argument {
        Expr::Identifier(identifier) => &identifier.value,
        Expr::Value(value) => match &value.value {
            Value::Boolean(enabled) => return !enabled,
            Value::Number(value, _) | Value::SingleQuotedString(value) => value,
            _ => return false,
        },
        _ => return false,
    };
    ["false", "off", "no", "0"]
        .iter()
        .any(|disabled| value.eq_ignore_ascii_case(disabled))
}

fn destructive_query(query: &Query) -> bool {
    fn destructive_body(body: &SetExpr) -> bool {
        match body {
            SetExpr::Update(stmt) | SetExpr::Delete(stmt) => destructive_statement(stmt),
            SetExpr::Query(query) => destructive_query(query),
            SetExpr::SetOperation { left, right, .. } => {
                destructive_body(left) || destructive_body(right)
            }
            _ => false,
        }
    }
    query.with.as_ref().is_some_and(|with| {
        with.cte_tables
            .iter()
            .any(|cte| destructive_query(&cte.query))
    }) || destructive_body(&query.body)
}

fn kind_of(statement: &Statement) -> StatementKind {
    match statement {
        Statement::Query(_) => StatementKind::Select,
        Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_)
        | Statement::Merge(_)
        | Statement::Copy { .. } => StatementKind::Dml,
        Statement::CreateTable(_)
        | Statement::CreateView(_)
        | Statement::CreateIndex(_)
        | Statement::CreateSchema { .. }
        | Statement::CreateDatabase { .. }
        | Statement::CreateFunction(_)
        | Statement::CreateProcedure { .. }
        | Statement::CreateTrigger(_)
        | Statement::CreateSequence { .. }
        | Statement::CreateType { .. }
        | Statement::CreateExtension(_)
        | Statement::CreateRole(_)
        | Statement::AlterTable(_)
        | Statement::AlterIndex { .. }
        | Statement::AlterView(_)
        | Statement::AlterSchema(_)
        | Statement::Drop { .. }
        | Statement::DropFunction(_)
        | Statement::DropProcedure { .. }
        | Statement::DropTrigger(_)
        | Statement::DropExtension(_)
        | Statement::Truncate(_)
        | Statement::RenameTable(_)
        | Statement::Comment { .. } => StatementKind::Ddl,
        Statement::StartTransaction { .. }
        | Statement::Commit { .. }
        | Statement::Rollback { .. }
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. } => StatementKind::Tx,
        _ => StatementKind::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_destructive_statements_by_scope() {
        for sql in [
            "UPDATE items SET name = (SELECT name FROM t WHERE id = 1)",
            "DELETE FROM items",
            "DROP TABLE items",
            "ALTER TABLE items ADD COLUMN flag int",
            "TRUNCATE TABLE items",
            "WITH removed AS (DELETE FROM items RETURNING *) SELECT * FROM removed",
            "EXPLAIN ANALYZE DELETE FROM items",
        ] {
            assert!(is_destructive(sql, Dialect::Postgres), "{sql}");
        }
        for sql in [
            "UPDATE items SET name = 'WHERE' WHERE id = 1",
            "DELETE FROM items WHERE id = 1",
            "SELECT 'DROP TABLE items', \"truncate\" FROM items",
        ] {
            assert!(!is_destructive(sql, Dialect::Postgres), "{sql}");
        }
        assert!(is_destructive("/*! DELETE */ FROM items", Dialect::Mysql));
    }

    #[test]
    fn distinguishes_executing_postgres_explain_from_planning() {
        for (options, expected) in [
            ("", false),
            ("ANALYZE", true),
            ("(VERBOSE, ANALYZE)", true),
            ("(ANALYZE TRUE)", true),
            ("(ANALYZE FALSE)", false),
            ("(ANALYZE OFF)", false),
            ("(ANALYZE 0)", false),
        ] {
            let sql = format!("EXPLAIN {options} UPDATE fixture SET n = 0");
            assert_eq!(is_destructive(&sql, Dialect::Postgres), expected, "{sql}");
        }
    }

    #[test]
    fn classifies_common_statements() {
        let cases = [
            ("SELECT 1", Dialect::Sqlite, StatementKind::Select),
            (
                "WITH x AS (SELECT 1) SELECT * FROM x",
                Dialect::Postgres,
                StatementKind::Select,
            ),
            (
                "INSERT INTO t VALUES (1)",
                Dialect::Mysql,
                StatementKind::Dml,
            ),
            ("UPDATE t SET a = 1", Dialect::Postgres, StatementKind::Dml),
            ("DELETE FROM t", Dialect::Sqlite, StatementKind::Dml),
            (
                "CREATE TABLE t (a int)",
                Dialect::Postgres,
                StatementKind::Ddl,
            ),
            ("DROP TABLE t", Dialect::Mysql, StatementKind::Ddl),
            (
                "ALTER TABLE t ADD COLUMN b int",
                Dialect::Sqlite,
                StatementKind::Ddl,
            ),
            ("TRUNCATE TABLE t", Dialect::Postgres, StatementKind::Ddl),
            ("BEGIN", Dialect::Postgres, StatementKind::Tx),
            ("COMMIT", Dialect::Mysql, StatementKind::Tx),
            ("ROLLBACK", Dialect::Sqlite, StatementKind::Tx),
        ];
        for (sql, dialect, kind) in cases {
            assert_eq!(classify(sql, dialect), kind, "{sql}");
        }
    }

    #[test]
    fn unreadable_or_multiple_statements_are_unknown() {
        assert_eq!(classify("SELEC 1", Dialect::Sqlite), StatementKind::Unknown);
        assert_eq!(classify("", Dialect::Postgres), StatementKind::Unknown);
        assert_eq!(
            classify("SELECT 1; SELECT 2", Dialect::Postgres),
            StatementKind::Unknown
        );
        assert_eq!(
            classify(
                "VACUUM FULL VERBOSE ANALYZE weird_vendor_thing",
                Dialect::Postgres
            ),
            StatementKind::Unknown
        );
        assert_eq!(StatementKind::Dml.as_str(), "dml");
    }
}
