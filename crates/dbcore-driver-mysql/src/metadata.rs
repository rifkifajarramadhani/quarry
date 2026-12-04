use dbcore_domain::{
    SchemaNode, SchemaNodeKind as Kind, TableColumnInfo, TableConstraintInfo, TableDescription,
    TableForeignKeyInfo, TableIndexInfo,
};
use mysql_async::{Conn, Result, prelude::Queryable};

pub(super) async fn introspect(conn: &mut Conn, path: &[String]) -> Result<Vec<SchemaNode>> {
    match path {
        [] => conn.query_map(
            "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA ORDER BY SCHEMA_NAME",
            |name: String| node(Kind::Database, name, None, true),
        ).await,
        [database] => conn.exec_map(
            "SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME",
            (database,),
            |(name, ty): (String, String)| node(
                if ty == "VIEW" || ty == "SYSTEM VIEW" { Kind::View } else { Kind::Table },
                name, None, true,
            ),
        ).await,
        [database, table] => describe(conn, database, table).await,
        _ => Ok(Vec::new()),
    }
}

async fn describe(conn: &mut Conn, database: &str, table: &str) -> Result<Vec<SchemaNode>> {
    let mut nodes = conn.exec_map(
        "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_KEY FROM information_schema.COLUMNS          WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
        (database, table),
        |(name, mut ty, nullable, key): (String, String, String, String)| {
            if nullable == "NO" { ty.push_str(" NOT NULL"); }
            if key == "PRI" { ty.push_str(" PRIMARY KEY"); }
            node(Kind::Column, name, Some(ty), false)
        },
    ).await?;
    let indexes = conn
        .exec_map(
            "SELECT INDEX_NAME, MIN(NON_UNIQUE), \
                    GROUP_CONCAT(COALESCE(COLUMN_NAME, '<expr>') ORDER BY SEQ_IN_INDEX SEPARATOR ', ') \
             FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
             GROUP BY INDEX_NAME ORDER BY INDEX_NAME",
            (database, table),
            |(name, non_unique, cols): (String, u64, Option<String>)| {
                let cols = cols.unwrap_or_default();
                let detail = if non_unique == 0 {
                    format!("UNIQUE ({cols})")
                } else {
                    format!("({cols})")
                };
                node(Kind::Index, name, Some(detail), false)
            },
        )
        .await?;
    nodes.extend(indexes);
    let foreign_keys = conn
        .exec_map(
            "SELECT CONSTRAINT_NAME, MIN(REFERENCED_TABLE_SCHEMA), MIN(REFERENCED_TABLE_NAME), \
                    GROUP_CONCAT(COLUMN_NAME ORDER BY ORDINAL_POSITION SEPARATOR ', '), \
                    GROUP_CONCAT(REFERENCED_COLUMN_NAME ORDER BY ORDINAL_POSITION SEPARATOR ', ') \
             FROM information_schema.KEY_COLUMN_USAGE \
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND REFERENCED_TABLE_NAME IS NOT NULL \
             GROUP BY CONSTRAINT_NAME ORDER BY CONSTRAINT_NAME",
            (database, table),
            |(name, schema, target, from_cols, to_cols): (
                String,
                String,
                String,
                Option<String>,
                Option<String>,
            )| {
                let from_cols = from_cols.unwrap_or_default();
                let to_cols = to_cols.unwrap_or_default();
                node(
                    Kind::ForeignKey,
                    name,
                    Some(format!(
                        "FOREIGN KEY ({from_cols}) REFERENCES {schema}.{target}({to_cols})"
                    )),
                    false,
                )
            },
        )
        .await?;
    nodes.extend(foreign_keys);
    Ok(nodes)
}

fn node(kind: Kind, name: String, detail: Option<String>, has_children: bool) -> SchemaNode {
    SchemaNode {
        kind,
        name,
        detail,
        has_children,
    }
}

/// Describes `[database, table]` or `[table]` in the current database.
/// Returns `None` when the path does not name an existing table or view, so
/// callers never plan edits or imports against an empty description.
pub(super) async fn describe_table(
    conn: &mut Conn,
    path: &[String],
) -> Result<Option<TableDescription>> {
    let (database, table) = match path {
        [database, table] => (database.clone(), table.clone()),
        [table] => {
            let current: Option<String> = conn.query_first("SELECT DATABASE()").await?;
            let Some(current) = current else {
                return Ok(None);
            };
            (current, table.clone())
        }
        _ => return Ok(None),
    };

    let meta: Option<(String, Option<String>)> = conn
        .exec_first(
            "SELECT TABLE_TYPE, TABLE_COMMENT FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
            (&database, &table),
        )
        .await?;
    let Some((table_type, comment)) = meta else {
        return Ok(None);
    };
    let is_view = table_type == "VIEW" || table_type == "SYSTEM VIEW";

    let columns: Vec<TableColumnInfo> = conn
        .exec_map(
            "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, COLUMN_KEY, EXTRA, COLUMN_COMMENT \
             FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
            (&database, &table),
            |(name, data_type, nullable, default_value, key, extra, col_comment): (
                String,
                String,
                String,
                Option<String>,
                String,
                String,
                String,
            )| TableColumnInfo {
                name,
                data_type,
                nullable: nullable == "YES",
                default_value,
                is_primary_key: key == "PRI",
                is_auto_increment: extra.to_ascii_lowercase().contains("auto_increment"),
                comment: (!col_comment.is_empty()).then_some(col_comment),
            },
        )
        .await?;

    let primary_key: Vec<String> = conn
        .exec_map(
            "SELECT COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE \
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND CONSTRAINT_NAME = 'PRIMARY' \
             ORDER BY ORDINAL_POSITION",
            (&database, &table),
            |name: String| name,
        )
        .await?;

    let indexes: Vec<TableIndexInfo> = conn
        .exec_map(
            "SELECT INDEX_NAME, MIN(NON_UNIQUE), \
                    GROUP_CONCAT(COALESCE(COLUMN_NAME, '<expr>') ORDER BY SEQ_IN_INDEX SEPARATOR ',') \
             FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
             GROUP BY INDEX_NAME ORDER BY INDEX_NAME",
            (&database, &table),
            |(name, non_unique, cols): (String, u64, Option<String>)| TableIndexInfo {
                primary: name == "PRIMARY",
                name,
                unique: non_unique == 0,
                columns: cols
                    .unwrap_or_default()
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect(),
            },
        )
        .await?;

    type FkRow = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let foreign_keys: Vec<TableForeignKeyInfo> = conn
        .exec_map(
            "SELECT kcu.CONSTRAINT_NAME, \
                    GROUP_CONCAT(kcu.COLUMN_NAME ORDER BY kcu.ORDINAL_POSITION SEPARATOR ','), \
                    MIN(CONCAT(kcu.REFERENCED_TABLE_SCHEMA, '.', kcu.REFERENCED_TABLE_NAME)), \
                    GROUP_CONCAT(kcu.REFERENCED_COLUMN_NAME ORDER BY kcu.ORDINAL_POSITION SEPARATOR ','), \
                    MIN(rc.UPDATE_RULE), MIN(rc.DELETE_RULE) \
             FROM information_schema.KEY_COLUMN_USAGE kcu \
             LEFT JOIN information_schema.REFERENTIAL_CONSTRAINTS rc \
               ON rc.CONSTRAINT_SCHEMA = kcu.TABLE_SCHEMA AND rc.CONSTRAINT_NAME = kcu.CONSTRAINT_NAME \
             WHERE kcu.TABLE_SCHEMA = ? AND kcu.TABLE_NAME = ? AND kcu.REFERENCED_TABLE_NAME IS NOT NULL \
             GROUP BY kcu.CONSTRAINT_NAME ORDER BY kcu.CONSTRAINT_NAME",
            (&database, &table),
            |(name, from_cols, target, to_cols, on_update, on_delete): FkRow| TableForeignKeyInfo {
                name,
                columns: from_cols
                    .unwrap_or_default()
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect(),
                referenced_table: target.unwrap_or_default(),
                referenced_columns: to_cols
                    .unwrap_or_default()
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect(),
                on_update,
                on_delete,
            },
        )
        .await?;

    let constraints: Vec<TableConstraintInfo> = conn
        .exec_map(
            "SELECT CONSTRAINT_NAME, CONSTRAINT_TYPE FROM information_schema.TABLE_CONSTRAINTS \
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY CONSTRAINT_NAME",
            (&database, &table),
            |(name, kind): (String, String)| TableConstraintInfo {
                name,
                kind,
                definition: None,
            },
        )
        .await?;

    let q_db = format!("`{}`", database.replace('`', "``"));
    let q_tbl = format!("`{}`", table.replace('`', "``"));
    let show_sql = if is_view {
        format!("SHOW CREATE VIEW {q_db}.{q_tbl}")
    } else {
        format!("SHOW CREATE TABLE {q_db}.{q_tbl}")
    };
    let ddl_row: Option<mysql_async::Row> = conn.query_first(show_sql).await.ok().flatten();
    let ddl = ddl_row
        .and_then(|row| row.get::<String, usize>(1))
        .unwrap_or_default();

    Ok(Some(TableDescription {
        schema: (!database.is_empty()).then_some(database),
        name: table,
        is_view,
        columns,
        primary_key,
        indexes,
        foreign_keys,
        constraints,
        comment: comment.filter(|c| !c.is_empty()),
        ddl,
    }))
}
