//! Dialect-safe SQL builders for structured table browsing (`db/browseTable`).
//!
//! Keeps identifier quoting, filter rendering, sorting, and paging strictly in
//! Rust so webviews and the extension host never concatenate SQL fragments.

use crate::Dialect;

/// Default row limit when browsing a table without an explicit limit.
pub const DEFAULT_BROWSE_LIMIT: u32 = 200;
/// Upper bound for a single table-browse page query.
pub const MAX_BROWSE_LIMIT: u32 = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowseFilterOp {
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
    Like,
    Ilike,
    IsNull,
    IsNotNull,
    In,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowseFilter {
    pub column: String,
    pub op: BrowseFilterOp,
    pub value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowseSort {
    pub column: String,
    pub descending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowseTableSpec {
    pub path: Vec<String>,
    pub filters: Vec<BrowseFilter>,
    pub raw_where: Option<String>,
    pub sort: Vec<BrowseSort>,
    pub limit: Option<u32>,
    pub offset: Option<u64>,
}

/// Quotes one SQL identifier using the dialect's delimiter and escaping rule.
#[must_use]
pub fn quote_ident(name: &str, dialect: Dialect) -> String {
    match dialect {
        Dialect::Mysql => format!("`{}`", name.replace('`', "``")),
        Dialect::Postgres | Dialect::Sqlite | Dialect::Mssql => {
            format!("\"{}\"", name.replace('"', "\"\""))
        }
    }
}

/// Quotes a string literal safely with doubled single quotes.
#[must_use]
pub fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Formats a tree path into a dialect-qualified relation reference.
///
/// Expected paths match `db/introspect`:
/// - SQLite: `["main", "table"]` or `["table"]` -> `"main"."table"` or `"table"`
/// - PostgreSQL: `["db", "schema", "table"]` or `["schema", "table"]` -> `"schema"."table"`
/// - MySQL: `["db", "table"]` or `["table"]` -> `` `db`.`table` `` or `` `table` ``
pub fn quote_relation_path(path: &[String], dialect: Dialect) -> Result<String, String> {
    if path.is_empty() {
        return Err("table path cannot be empty".into());
    }
    if path.iter().any(|segment| segment.is_empty()) {
        return Err("table path contains an empty identifier".into());
    }
    let parts: &[String] = match dialect {
        Dialect::Postgres if path.len() >= 3 => &path[path.len() - 2..],
        Dialect::Mysql | Dialect::Sqlite if path.len() >= 2 => &path[path.len() - 2..],
        _ => path,
    };
    Ok(parts
        .iter()
        .map(|part| quote_ident(part, dialect))
        .collect::<Vec<_>>()
        .join("."))
}

/// Builds a dialect-safe `SELECT *` statement for browsing a table or view.
pub fn build_browse_table_sql(spec: &BrowseTableSpec, dialect: Dialect) -> Result<String, String> {
    let relation = quote_relation_path(&spec.path, dialect)?;
    let mut sql = format!("SELECT * FROM {relation}");

    let mut predicates = Vec::new();
    for filter in &spec.filters {
        if filter.column.is_empty() {
            return Err("filter column cannot be empty".into());
        }
        let col = quote_ident(&filter.column, dialect);
        let clause = match filter.op {
            BrowseFilterOp::IsNull => format!("{col} IS NULL"),
            BrowseFilterOp::IsNotNull => format!("{col} IS NOT NULL"),
            BrowseFilterOp::In => {
                let raw = filter
                    .value
                    .as_deref()
                    .ok_or_else(|| format!("filter on {} requires a value", filter.column))?;
                let items: Vec<String> = raw
                    .split(',')
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(quote_literal)
                    .collect();
                if items.is_empty() {
                    return Err(format!(
                        "IN filter on {} requires at least one value",
                        filter.column
                    ));
                }
                format!("{col} IN ({})", items.join(", "))
            }
            BrowseFilterOp::Ilike => {
                let raw = filter
                    .value
                    .as_deref()
                    .ok_or_else(|| format!("filter on {} requires a value", filter.column))?;
                let lit = quote_literal(raw);
                if dialect == Dialect::Postgres {
                    format!("{col} ILIKE {lit}")
                } else {
                    format!("LOWER({col}) LIKE LOWER({lit})")
                }
            }
            op => {
                let raw = filter
                    .value
                    .as_deref()
                    .ok_or_else(|| format!("filter on {} requires a value", filter.column))?;
                let op_str = match op {
                    BrowseFilterOp::Eq => "=",
                    BrowseFilterOp::Neq => "<>",
                    BrowseFilterOp::Lt => "<",
                    BrowseFilterOp::Lte => "<=",
                    BrowseFilterOp::Gt => ">",
                    BrowseFilterOp::Gte => ">=",
                    BrowseFilterOp::Like => "LIKE",
                    BrowseFilterOp::Ilike
                    | BrowseFilterOp::IsNull
                    | BrowseFilterOp::IsNotNull
                    | BrowseFilterOp::In => unreachable!(),
                };
                format!("{col} {op_str} {}", quote_literal(raw))
            }
        };
        predicates.push(clause);
    }

    if let Some(raw_where) = spec.raw_where.as_deref().map(str::trim)
        && !raw_where.is_empty()
    {
        if raw_where.contains(';') {
            return Err("raw WHERE clause cannot contain semicolons".into());
        }
        predicates.push(format!("({raw_where})"));
    }

    if !predicates.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&predicates.join(" AND "));
    }

    if !spec.sort.is_empty() {
        let mut order_parts = Vec::with_capacity(spec.sort.len());
        for sort in &spec.sort {
            if sort.column.is_empty() {
                return Err("sort column cannot be empty".into());
            }
            let col = quote_ident(&sort.column, dialect);
            let dir = if sort.descending { "DESC" } else { "ASC" };
            order_parts.push(format!("{col} {dir}"));
        }
        sql.push_str(" ORDER BY ");
        sql.push_str(&order_parts.join(", "));
    }

    let limit = spec
        .limit
        .unwrap_or(DEFAULT_BROWSE_LIMIT)
        .clamp(1, MAX_BROWSE_LIMIT);
    sql.push_str(&format!(" LIMIT {limit}"));
    if let Some(offset) = spec.offset.filter(|value| *value > 0) {
        sql.push_str(&format!(" OFFSET {offset}"));
    }
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_dialect_quoted_browse_queries() {
        let spec = BrowseTableSpec {
            path: vec!["app".into(), "public".into(), "user\"s".into()],
            filters: vec![
                BrowseFilter {
                    column: "name".into(),
                    op: BrowseFilterOp::Ilike,
                    value: Some("%o'brien%".into()),
                },
                BrowseFilter {
                    column: "deleted_at".into(),
                    op: BrowseFilterOp::IsNull,
                    value: None,
                },
                BrowseFilter {
                    column: "role".into(),
                    op: BrowseFilterOp::In,
                    value: Some("admin, editor".into()),
                },
            ],
            raw_where: Some("active = true".into()),
            sort: vec![BrowseSort {
                column: "created_at".into(),
                descending: true,
            }],
            limit: Some(50),
            offset: Some(100),
        };

        let pg = build_browse_table_sql(&spec, Dialect::Postgres).unwrap();
        assert_eq!(
            pg,
            "SELECT * FROM \"public\".\"user\"\"s\" WHERE \"name\" ILIKE '%o''brien%' AND \"deleted_at\" IS NULL AND \"role\" IN ('admin', 'editor') AND (active = true) ORDER BY \"created_at\" DESC LIMIT 50 OFFSET 100"
        );

        let mysql = build_browse_table_sql(
            &BrowseTableSpec {
                path: vec!["shop".into(), "ord`ers".into()],
                filters: vec![BrowseFilter {
                    column: "status".into(),
                    op: BrowseFilterOp::Ilike,
                    value: Some("open%".into()),
                }],
                raw_where: None,
                sort: vec![],
                limit: None,
                offset: None,
            },
            Dialect::Mysql,
        )
        .unwrap();
        assert_eq!(
            mysql,
            "SELECT * FROM `shop`.`ord``ers` WHERE LOWER(`status`) LIKE LOWER('open%') LIMIT 200"
        );
    }

    #[test]
    fn rejects_semicolons_in_raw_where_and_empty_paths() {
        let err = build_browse_table_sql(
            &BrowseTableSpec {
                path: vec!["main".into(), "items".into()],
                filters: vec![],
                raw_where: Some("1=1; DROP TABLE items".into()),
                sort: vec![],
                limit: Some(10),
                offset: None,
            },
            Dialect::Sqlite,
        );
        assert!(err.is_err());

        let empty = build_browse_table_sql(
            &BrowseTableSpec {
                path: vec![],
                filters: vec![],
                raw_where: None,
                sort: vec![],
                limit: None,
                offset: None,
            },
            Dialect::Sqlite,
        );
        assert!(empty.is_err());
    }
}
