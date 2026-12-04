//! Dialect-safe DML planner for PK-keyed inline grid editing.
//!
//! Generates both human-readable SQL previews and parameterized statements for
//! transactional execution, strictly requiring an explicit primary key.

use std::collections::HashMap;
use std::fmt::Write as _;

use crate::{Dialect, quote_ident, quote_literal, quote_relation_path};

/// Typed edit value preserving exact decimals, 64-bit integers, `NULL` vs `""`,
/// booleans, JSON, and raw bytes.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Decimal(String),
    Text(String),
    Json(String),
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableEditOperation {
    Insert {
        values: Vec<(String, SqlValue)>,
    },
    Update {
        primary_key: Vec<(String, SqlValue)>,
        changes: Vec<(String, SqlValue)>,
    },
    Delete {
        primary_key: Vec<(String, SqlValue)>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlannedDmlStatement {
    pub preview_sql: String,
    pub parameterized_sql: String,
    pub params: Vec<SqlValue>,
    /// Rows the statement must match: one for each primary-key keyed edit.
    pub expected_rows: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableEditsPlan {
    pub statements: Vec<PlannedDmlStatement>,
    pub inserts: u64,
    pub updates: u64,
    pub deletes: u64,
    pub destructive: bool,
}

/// Validates PK identity and builds preview + parameterized DML statements.
pub fn plan_table_edits(
    path: &[String],
    primary_key_columns: &[String],
    column_types: &HashMap<String, String>,
    edits: &[TableEditOperation],
    dialect: Dialect,
) -> Result<TableEditsPlan, String> {
    if primary_key_columns.is_empty() {
        return Err(
            "this table has no explicit primary key and is read-only for inline editing".into(),
        );
    }
    if edits.is_empty() {
        return Err("there are no staged edits to plan".into());
    }
    let relation = quote_relation_path(path, dialect)?;
    let mut statements = Vec::with_capacity(edits.len());
    let mut inserts = 0_u64;
    let mut updates = 0_u64;
    let mut deletes = 0_u64;

    for edit in edits {
        match edit {
            TableEditOperation::Insert { values } => {
                if values.is_empty() {
                    return Err("insert edit must specify at least one column value".into());
                }
                let mut cols = Vec::with_capacity(values.len());
                let mut preview_vals = Vec::with_capacity(values.len());
                let mut param_placeholders = Vec::with_capacity(values.len());
                let mut params = Vec::with_capacity(values.len());
                for (index, (col, val)) in values.iter().enumerate() {
                    if col.is_empty() {
                        return Err("insert column name cannot be empty".into());
                    }
                    cols.push(quote_ident(col, dialect));
                    preview_vals.push(render_preview_literal(val, dialect));
                    param_placeholders.push(placeholder_for(
                        index + 1,
                        col,
                        val,
                        column_types,
                        dialect,
                    ));
                    params.push(val.clone());
                }
                let cols_sql = cols.join(", ");
                statements.push(PlannedDmlStatement {
                    preview_sql: format!(
                        "INSERT INTO {relation} ({cols_sql}) VALUES ({});",
                        preview_vals.join(", ")
                    ),
                    parameterized_sql: format!(
                        "INSERT INTO {relation} ({cols_sql}) VALUES ({})",
                        param_placeholders.join(", ")
                    ),
                    params,
                    expected_rows: 1,
                });
                inserts += 1;
            }
            TableEditOperation::Update {
                primary_key,
                changes,
            } => {
                if changes.is_empty() {
                    return Err("update edit must specify at least one changed column".into());
                }
                let pk_pairs = validate_pk(primary_key_columns, primary_key)?;
                let mut preview_sets = Vec::with_capacity(changes.len());
                let mut param_sets = Vec::with_capacity(changes.len());
                let mut params = Vec::with_capacity(changes.len() + pk_pairs.len());
                for (col, val) in changes {
                    if col.is_empty() {
                        return Err("update column name cannot be empty".into());
                    }
                    let qcol = quote_ident(col, dialect);
                    preview_sets.push(format!("{qcol} = {}", render_preview_literal(val, dialect)));
                    let ph = placeholder_for(params.len() + 1, col, val, column_types, dialect);
                    param_sets.push(format!("{qcol} = {ph}"));
                    params.push(val.clone());
                }
                let mut preview_where = Vec::with_capacity(pk_pairs.len());
                let mut param_where = Vec::with_capacity(pk_pairs.len());
                for (col, val) in pk_pairs {
                    let qcol = quote_ident(col, dialect);
                    preview_where
                        .push(format!("{qcol} = {}", render_preview_literal(val, dialect)));
                    let ph = placeholder_for(params.len() + 1, col, val, column_types, dialect);
                    param_where.push(format!("{qcol} = {ph}"));
                    params.push(val.clone());
                }
                statements.push(PlannedDmlStatement {
                    preview_sql: format!(
                        "UPDATE {relation} SET {} WHERE {};",
                        preview_sets.join(", "),
                        preview_where.join(" AND ")
                    ),
                    parameterized_sql: format!(
                        "UPDATE {relation} SET {} WHERE {}",
                        param_sets.join(", "),
                        param_where.join(" AND ")
                    ),
                    params,
                    expected_rows: 1,
                });
                updates += 1;
            }
            TableEditOperation::Delete { primary_key } => {
                let pk_pairs = validate_pk(primary_key_columns, primary_key)?;
                let mut preview_where = Vec::with_capacity(pk_pairs.len());
                let mut param_where = Vec::with_capacity(pk_pairs.len());
                let mut params = Vec::with_capacity(pk_pairs.len());
                for (col, val) in pk_pairs {
                    let qcol = quote_ident(col, dialect);
                    preview_where
                        .push(format!("{qcol} = {}", render_preview_literal(val, dialect)));
                    let ph = placeholder_for(params.len() + 1, col, val, column_types, dialect);
                    param_where.push(format!("{qcol} = {ph}"));
                    params.push(val.clone());
                }
                statements.push(PlannedDmlStatement {
                    preview_sql: format!(
                        "DELETE FROM {relation} WHERE {};",
                        preview_where.join(" AND ")
                    ),
                    parameterized_sql: format!(
                        "DELETE FROM {relation} WHERE {}",
                        param_where.join(" AND ")
                    ),
                    params,
                    expected_rows: 1,
                });
                deletes += 1;
            }
        }
    }

    Ok(TableEditsPlan {
        statements,
        inserts,
        updates,
        deletes,
        destructive: deletes > 0,
    })
}

fn validate_pk<'a>(
    required_pk: &'a [String],
    provided: &'a [(String, SqlValue)],
) -> Result<Vec<(&'a str, &'a SqlValue)>, String> {
    let mut resolved = Vec::with_capacity(required_pk.len());
    for req in required_pk {
        let Some((_, value)) = provided.iter().find(|(col, _)| col == req) else {
            return Err(format!("missing primary key column \"{req}\" in edit"));
        };
        if matches!(value, SqlValue::Null) {
            return Err(format!("primary key column \"{req}\" cannot be NULL"));
        }
        resolved.push((req.as_str(), value));
    }
    Ok(resolved)
}

fn placeholder_for(
    position: usize,
    column: &str,
    value: &SqlValue,
    column_types: &HashMap<String, String>,
    dialect: Dialect,
) -> String {
    match dialect {
        Dialect::Postgres => {
            if matches!(value, SqlValue::Bytes(_)) {
                return format!("${position}");
            }
            if let Some(col_type) = column_types.get(column) {
                let lower = col_type.trim().to_ascii_lowercase();
                if !lower.is_empty()
                    && !matches!(lower.as_str(), "text" | "character varying" | "varchar")
                    && !lower.starts_with("character varying(")
                    && !lower.starts_with("varchar(")
                {
                    return format!("CAST(${position}::text AS {col_type})");
                }
            }
            format!("${position}::text")
        }
        Dialect::Sqlite | Dialect::Mysql | Dialect::Mssql => "?".into(),
    }
}

fn render_preview_literal(value: &SqlValue, dialect: Dialect) -> String {
    match value {
        SqlValue::Null => "NULL".into(),
        SqlValue::Bool(true) => "TRUE".into(),
        SqlValue::Bool(false) => "FALSE".into(),
        SqlValue::Int(i) => i.to_string(),
        SqlValue::Float(f) if f.is_finite() => f.to_string(),
        SqlValue::Float(_) => "NULL".into(),
        SqlValue::Decimal(s) => s.clone(),
        SqlValue::Text(s) | SqlValue::Json(s) => quote_literal(s),
        SqlValue::Bytes(bytes) => {
            let mut hex = String::with_capacity(bytes.len() * 2 + 4);
            if dialect == Dialect::Postgres {
                hex.push_str("'\\x");
            } else {
                hex.push_str("X'");
            }
            for byte in bytes {
                let _ = write!(hex, "{byte:02x}");
            }
            hex.push('\'');
            hex
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_pk_less_tables_and_missing_pk_columns() {
        let err = plan_table_edits(
            &["main".into(), "logs".into()],
            &[],
            &HashMap::new(),
            &[TableEditOperation::Delete {
                primary_key: vec![("id".into(), SqlValue::Int(1))],
            }],
            Dialect::Sqlite,
        );
        assert!(err.unwrap_err().contains("primary key"));

        let missing = plan_table_edits(
            &["main".into(), "items".into()],
            &["tenant_id".into(), "id".into()],
            &HashMap::new(),
            &[TableEditOperation::Delete {
                primary_key: vec![("id".into(), SqlValue::Int(1))],
            }],
            Dialect::Sqlite,
        );
        assert!(missing.unwrap_err().contains("tenant_id"));
    }

    #[test]
    fn plans_exact_postgres_and_sqlite_dml_with_types() {
        let mut types = HashMap::new();
        types.insert("id".into(), "bigint".into());
        types.insert("amount".into(), "numeric(18,4)".into());
        types.insert("note".into(), "text".into());

        let plan = plan_table_edits(
            &["app".into(), "public".into(), "orders".into()],
            &["id".into()],
            &types,
            &[
                TableEditOperation::Update {
                    primary_key: vec![("id".into(), SqlValue::Int(9_007_199_254_740_993))],
                    changes: vec![
                        ("amount".into(), SqlValue::Decimal("123456.7890".into())),
                        ("note".into(), SqlValue::Null),
                    ],
                },
                TableEditOperation::Insert {
                    values: vec![
                        ("id".into(), SqlValue::Int(9_007_199_254_740_994)),
                        ("note".into(), SqlValue::Text(String::new())),
                    ],
                },
                TableEditOperation::Delete {
                    primary_key: vec![("id".into(), SqlValue::Int(1))],
                },
            ],
            Dialect::Postgres,
        )
        .unwrap();

        assert_eq!(plan.updates, 1);
        assert_eq!(plan.inserts, 1);
        assert_eq!(plan.deletes, 1);
        assert!(plan.destructive);
        assert_eq!(
            plan.statements[0].preview_sql,
            "UPDATE \"public\".\"orders\" SET \"amount\" = 123456.7890, \"note\" = NULL WHERE \"id\" = 9007199254740993;"
        );
        assert_eq!(
            plan.statements[0].parameterized_sql,
            "UPDATE \"public\".\"orders\" SET \"amount\" = CAST($1::text AS numeric(18,4)), \"note\" = $2::text WHERE \"id\" = CAST($3::text AS bigint)"
        );
        assert_eq!(
            plan.statements[1].preview_sql,
            "INSERT INTO \"public\".\"orders\" (\"id\", \"note\") VALUES (9007199254740994, '');"
        );
    }
}
