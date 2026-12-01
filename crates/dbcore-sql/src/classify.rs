//! Best-effort statement classification with `sqlparser`.
//!
//! Classification informs the UI (and, later, safety prompts). It never
//! gates execution: anything the parser cannot read is `Unknown`, and the
//! statement still runs exactly as written.

use std::panic::{AssertUnwindSafe, catch_unwind};

use sqlparser::ast::Statement;
use sqlparser::dialect::{
    Dialect as ParserDialect, MsSqlDialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect,
};
use sqlparser::parser::Parser;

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
    let parser_dialect: &dyn ParserDialect = match dialect {
        Dialect::Sqlite => &SQLiteDialect {},
        Dialect::Postgres => &PostgreSqlDialect {},
        Dialect::Mysql => &MySqlDialect {},
        Dialect::Mssql => &MsSqlDialect {},
    };
    // The parser is third-party code fed arbitrary user text; a bug there
    // must not take down the core.
    let parsed = catch_unwind(AssertUnwindSafe(|| Parser::parse_sql(parser_dialect, sql)));
    match parsed {
        Ok(Ok(statements)) if statements.len() == 1 => kind_of(&statements[0]),
        _ => StatementKind::Unknown,
    }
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
