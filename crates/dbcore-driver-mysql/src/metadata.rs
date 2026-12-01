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
    let indexes = conn.exec_map(
        "SELECT DISTINCT INDEX_NAME, NON_UNIQUE FROM information_schema.STATISTICS          WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY INDEX_NAME",
        (database, table),
        |(name, non_unique): (String, u64)| node(
            Kind::Index, name, (non_unique == 0).then(|| "unique".into()), false,
        ),
    ).await?;
    nodes.extend(indexes);
    let foreign_keys = conn.exec_map(
        "SELECT DISTINCT CONSTRAINT_NAME, REFERENCED_TABLE_SCHEMA, REFERENCED_TABLE_NAME          FROM information_schema.KEY_COLUMN_USAGE WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?          AND REFERENCED_TABLE_NAME IS NOT NULL ORDER BY CONSTRAINT_NAME",
        (database, table),
        |(name, schema, target): (String, String, String)| node(
            Kind::ForeignKey, name, Some(format!("{schema}.{target}")), false,
        ),
    ).await?;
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
