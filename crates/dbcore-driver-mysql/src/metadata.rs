use dbcore_domain::{SchemaNode, SchemaNodeKind as Kind};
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
