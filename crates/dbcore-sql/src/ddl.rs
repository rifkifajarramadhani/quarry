//! Dialect-safe DDL generator for the visual Table Designer and explorer object
//! operations (`db/planTableDdl`).

use crate::{Dialect, quote_ident, quote_relation_path};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DdlColumn {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default_value: Option<String>,
    pub primary_key: bool,
    pub auto_increment: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DdlIndex {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DdlForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub referenced_table: String,
    pub referenced_columns: Vec<String>,
    pub on_update: Option<String>,
    pub on_delete: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlterTableChange {
    AddColumn(DdlColumn),
    DropColumn {
        name: String,
    },
    RenameColumn {
        from: String,
        to: String,
    },
    AlterColumn {
        name: String,
        data_type: String,
        nullable: bool,
        default_value: Option<String>,
    },
    AddIndex(DdlIndex),
    DropIndex {
        name: String,
    },
    AddForeignKey(DdlForeignKey),
    DropForeignKey {
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DdlOperationSpec {
    CreateTable {
        schema: Option<String>,
        name: String,
        columns: Vec<DdlColumn>,
        primary_key: Vec<String>,
        indexes: Vec<DdlIndex>,
        foreign_keys: Vec<DdlForeignKey>,
    },
    AlterTable {
        path: Vec<String>,
        changes: Vec<AlterTableChange>,
    },
    RenameTable {
        path: Vec<String>,
        new_name: String,
    },
    TruncateTable {
        path: Vec<String>,
    },
    DropTable {
        path: Vec<String>,
        if_exists: bool,
    },
    DropView {
        path: Vec<String>,
        if_exists: bool,
    },
    CreateDatabase {
        name: String,
    },
    DropDatabase {
        name: String,
        if_exists: bool,
    },
    CreateSchema {
        name: String,
    },
    DropSchema {
        name: String,
        if_exists: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DdlPlan {
    pub statements: Vec<String>,
    pub destructive: bool,
    pub warnings: Vec<String>,
}

/// Generates dialect-correct DDL preview statements and safety warnings.
pub fn plan_ddl(operation: &DdlOperationSpec, dialect: Dialect) -> Result<DdlPlan, String> {
    let mut statements = Vec::new();
    let mut warnings = Vec::new();
    let mut destructive = false;

    match operation {
        DdlOperationSpec::CreateTable {
            schema,
            name,
            columns,
            primary_key,
            indexes,
            foreign_keys,
        } => {
            if name.trim().is_empty() {
                return Err("table name cannot be empty".into());
            }
            if columns.is_empty() {
                return Err("table must define at least one column".into());
            }
            let relation = match schema.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(sch) => format!(
                    "{}.{}",
                    quote_ident(sch, dialect),
                    quote_ident(name.trim(), dialect)
                ),
                None => quote_ident(name.trim(), dialect),
            };
            let pk_cols: Vec<String> = if primary_key.is_empty() {
                columns
                    .iter()
                    .filter(|c| c.primary_key)
                    .map(|c| c.name.clone())
                    .collect()
            } else {
                primary_key.clone()
            };
            let single_sqlite_auto_pk = dialect == Dialect::Sqlite
                && pk_cols.len() == 1
                && columns
                    .iter()
                    .any(|c| c.name == pk_cols[0] && c.auto_increment);

            let mut defs = Vec::with_capacity(columns.len() + foreign_keys.len() + 1);
            for col in columns {
                defs.push(render_column_def(
                    col,
                    dialect,
                    single_sqlite_auto_pk && pk_cols.first().is_some_and(|pk| pk == &col.name),
                )?);
            }
            if !pk_cols.is_empty() && !single_sqlite_auto_pk {
                let cols: Vec<String> = pk_cols.iter().map(|c| quote_ident(c, dialect)).collect();
                defs.push(format!("    PRIMARY KEY ({})", cols.join(", ")));
            }
            for fk in foreign_keys {
                defs.push(format!("    {}", render_fk_clause(fk, dialect)?));
            }
            statements.push(format!(
                "CREATE TABLE {relation} (\n{}\n);",
                defs.join(",\n")
            ));

            for idx in indexes {
                statements.push(render_create_index(&relation, idx, dialect)?);
            }
        }
        DdlOperationSpec::AlterTable { path, changes } => {
            if changes.is_empty() {
                return Err("no table alterations were specified".into());
            }
            let relation = quote_relation_path(path, dialect)?;
            for change in changes {
                match change {
                    AlterTableChange::AddColumn(col) => {
                        let col_sql = render_column_def(col, dialect, false)?;
                        statements.push(format!(
                            "ALTER TABLE {relation} ADD COLUMN {};",
                            col_sql.trim()
                        ));
                    }
                    AlterTableChange::DropColumn { name } => {
                        if name.trim().is_empty() {
                            return Err("column name cannot be empty".into());
                        }
                        destructive = true;
                        warnings.push(format!(
                            "Dropping column \"{name}\" permanently removes its data."
                        ));
                        statements.push(format!(
                            "ALTER TABLE {relation} DROP COLUMN {};",
                            quote_ident(name.trim(), dialect)
                        ));
                    }
                    AlterTableChange::RenameColumn { from, to } => {
                        if from.trim().is_empty() || to.trim().is_empty() {
                            return Err("rename column requires both old and new names".into());
                        }
                        statements.push(format!(
                            "ALTER TABLE {relation} RENAME COLUMN {} TO {};",
                            quote_ident(from.trim(), dialect),
                            quote_ident(to.trim(), dialect)
                        ));
                    }
                    AlterTableChange::AlterColumn {
                        name,
                        data_type,
                        nullable,
                        default_value,
                    } => {
                        if name.trim().is_empty() || data_type.trim().is_empty() {
                            return Err("alter column requires a name and data type".into());
                        }
                        destructive = true;
                        let qcol = quote_ident(name.trim(), dialect);
                        match dialect {
                            Dialect::Postgres => {
                                statements.push(format!(
                                    "ALTER TABLE {relation} ALTER COLUMN {qcol} TYPE {};",
                                    data_type.trim()
                                ));
                                statements.push(format!(
                                    "ALTER TABLE {relation} ALTER COLUMN {qcol} {};",
                                    if *nullable {
                                        "DROP NOT NULL"
                                    } else {
                                        "SET NOT NULL"
                                    }
                                ));
                                match default_value
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    Some(def) => statements.push(format!(
                                        "ALTER TABLE {relation} ALTER COLUMN {qcol} SET DEFAULT {def};"
                                    )),
                                    None => statements.push(format!(
                                        "ALTER TABLE {relation} ALTER COLUMN {qcol} DROP DEFAULT;"
                                    )),
                                }
                            }
                            Dialect::Mysql => {
                                let null_kw = if *nullable { "NULL" } else { "NOT NULL" };
                                let def_part = default_value
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map_or_else(String::new, |d| format!(" DEFAULT {d}"));
                                statements.push(format!(
                                    "ALTER TABLE {relation} MODIFY COLUMN {qcol} {} {null_kw}{def_part};",
                                    data_type.trim()
                                ));
                            }
                            Dialect::Sqlite | Dialect::Mssql => {
                                return Err(format!(
                                    "SQLite does not support ALTER COLUMN \"{name}\" in place; recreate the table in a transaction (CREATE TABLE new -> INSERT INTO new SELECT ... -> DROP TABLE old -> ALTER TABLE new RENAME TO old)."
                                ));
                            }
                        }
                    }
                    AlterTableChange::AddIndex(idx) => {
                        statements.push(render_create_index(&relation, idx, dialect)?);
                    }
                    AlterTableChange::DropIndex { name } => {
                        if name.trim().is_empty() {
                            return Err("index name cannot be empty".into());
                        }
                        destructive = true;
                        let qidx = quote_ident(name.trim(), dialect);
                        match dialect {
                            Dialect::Mysql => {
                                statements.push(format!("DROP INDEX {qidx} ON {relation};"));
                            }
                            _ => {
                                statements.push(format!("DROP INDEX {qidx};"));
                            }
                        }
                    }
                    AlterTableChange::AddForeignKey(fk) => {
                        if dialect == Dialect::Sqlite {
                            return Err(
                                "SQLite does not support ADD CONSTRAINT FOREIGN KEY via ALTER TABLE; recreate the table to add foreign keys.".into()
                            );
                        }
                        statements.push(format!(
                            "ALTER TABLE {relation} ADD {};",
                            render_fk_clause(fk, dialect)?
                        ));
                    }
                    AlterTableChange::DropForeignKey { name } => {
                        if name.trim().is_empty() {
                            return Err("foreign key name cannot be empty".into());
                        }
                        destructive = true;
                        let qfk = quote_ident(name.trim(), dialect);
                        match dialect {
                            Dialect::Postgres => {
                                statements
                                    .push(format!("ALTER TABLE {relation} DROP CONSTRAINT {qfk};"));
                            }
                            Dialect::Mysql => {
                                statements.push(format!(
                                    "ALTER TABLE {relation} DROP FOREIGN KEY {qfk};"
                                ));
                            }
                            Dialect::Sqlite | Dialect::Mssql => {
                                return Err(
                                    "SQLite does not support DROP FOREIGN KEY via ALTER TABLE; recreate the table to remove foreign keys.".into()
                                );
                            }
                        }
                    }
                }
            }
        }
        DdlOperationSpec::RenameTable { path, new_name } => {
            if new_name.trim().is_empty() {
                return Err("new table name cannot be empty".into());
            }
            let relation = quote_relation_path(path, dialect)?;
            statements.push(format!(
                "ALTER TABLE {relation} RENAME TO {};",
                quote_ident(new_name.trim(), dialect)
            ));
        }
        DdlOperationSpec::TruncateTable { path } => {
            let relation = quote_relation_path(path, dialect)?;
            destructive = true;
            warnings.push("Truncating removes every row in the table.".into());
            if dialect == Dialect::Sqlite {
                statements.push(format!("DELETE FROM {relation};"));
            } else {
                statements.push(format!("TRUNCATE TABLE {relation};"));
            }
        }
        DdlOperationSpec::DropTable { path, if_exists } => {
            let relation = quote_relation_path(path, dialect)?;
            destructive = true;
            warnings.push("Dropping the table permanently deletes its schema and all rows.".into());
            let cond = if *if_exists { "IF EXISTS " } else { "" };
            statements.push(format!("DROP TABLE {cond}{relation};"));
        }
        DdlOperationSpec::DropView { path, if_exists } => {
            let relation = quote_relation_path(path, dialect)?;
            destructive = true;
            let cond = if *if_exists { "IF EXISTS " } else { "" };
            statements.push(format!("DROP VIEW {cond}{relation};"));
        }
        DdlOperationSpec::CreateDatabase { name } => {
            if name.trim().is_empty() {
                return Err("database name cannot be empty".into());
            }
            if dialect == Dialect::Sqlite {
                return Err("SQLite databases are files; use Open SQLite Database instead.".into());
            }
            statements.push(format!(
                "CREATE DATABASE {};",
                quote_ident(name.trim(), dialect)
            ));
        }
        DdlOperationSpec::DropDatabase { name, if_exists } => {
            if name.trim().is_empty() {
                return Err("database name cannot be empty".into());
            }
            if dialect == Dialect::Sqlite {
                return Err("SQLite does not support DROP DATABASE.".into());
            }
            destructive = true;
            warnings.push(format!(
                "Dropping database \"{name}\" permanently destroys all tables and data inside it."
            ));
            let cond = if *if_exists { "IF EXISTS " } else { "" };
            statements.push(format!(
                "DROP DATABASE {cond}{};",
                quote_ident(name.trim(), dialect)
            ));
        }
        DdlOperationSpec::CreateSchema { name } => {
            if name.trim().is_empty() {
                return Err("schema name cannot be empty".into());
            }
            if dialect != Dialect::Postgres {
                return Err("CREATE SCHEMA is supported on PostgreSQL profiles.".into());
            }
            statements.push(format!(
                "CREATE SCHEMA {};",
                quote_ident(name.trim(), dialect)
            ));
        }
        DdlOperationSpec::DropSchema { name, if_exists } => {
            if name.trim().is_empty() {
                return Err("schema name cannot be empty".into());
            }
            if dialect != Dialect::Postgres {
                return Err("DROP SCHEMA is supported on PostgreSQL profiles.".into());
            }
            destructive = true;
            warnings.push(format!(
                "Dropping schema \"{name}\" permanently removes objects inside it."
            ));
            let cond = if *if_exists { "IF EXISTS " } else { "" };
            statements.push(format!(
                "DROP SCHEMA {cond}{};",
                quote_ident(name.trim(), dialect)
            ));
        }
    }

    Ok(DdlPlan {
        statements,
        destructive,
        warnings,
    })
}

fn render_column_def(
    col: &DdlColumn,
    dialect: Dialect,
    inline_sqlite_pk_auto: bool,
) -> Result<String, String> {
    if col.name.trim().is_empty() {
        return Err("column name cannot be empty".into());
    }
    if col.data_type.trim().is_empty() {
        return Err(format!("column \"{}\" must specify a data type", col.name));
    }
    let qname = quote_ident(col.name.trim(), dialect);
    let mut line = if inline_sqlite_pk_auto {
        format!("    {qname} INTEGER PRIMARY KEY AUTOINCREMENT")
    } else if col.auto_increment && dialect == Dialect::Postgres {
        let lower = col.data_type.trim().to_ascii_lowercase();
        let pg_type = if lower.contains("big") {
            "BIGINT GENERATED BY DEFAULT AS IDENTITY"
        } else {
            "INTEGER GENERATED BY DEFAULT AS IDENTITY"
        };
        format!("    {qname} {pg_type}")
    } else {
        format!("    {qname} {}", col.data_type.trim())
    };
    if !col.nullable && !inline_sqlite_pk_auto {
        line.push_str(" NOT NULL");
    }
    if col.auto_increment && dialect == Dialect::Mysql {
        line.push_str(" AUTO_INCREMENT");
    }
    if let Some(default) = col
        .default_value
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        line.push_str(&format!(" DEFAULT {default}"));
    }
    Ok(line)
}

fn render_create_index(relation: &str, idx: &DdlIndex, dialect: Dialect) -> Result<String, String> {
    if idx.name.trim().is_empty() {
        return Err("index name cannot be empty".into());
    }
    if idx.columns.is_empty() {
        return Err(format!(
            "index \"{}\" must include at least one column",
            idx.name
        ));
    }
    let unique = if idx.unique { "UNIQUE " } else { "" };
    let cols: Vec<String> = idx
        .columns
        .iter()
        .map(|c| quote_ident(c.trim(), dialect))
        .collect();
    Ok(format!(
        "CREATE {unique}INDEX {} ON {relation} ({});",
        quote_ident(idx.name.trim(), dialect),
        cols.join(", ")
    ))
}

fn render_fk_clause(fk: &DdlForeignKey, dialect: Dialect) -> Result<String, String> {
    if fk.columns.is_empty() || fk.referenced_columns.is_empty() {
        return Err("foreign key must specify local and referenced columns".into());
    }
    if fk.referenced_table.trim().is_empty() {
        return Err("foreign key must specify a referenced table".into());
    }
    let from: Vec<String> = fk
        .columns
        .iter()
        .map(|c| quote_ident(c.trim(), dialect))
        .collect();
    let to: Vec<String> = fk
        .referenced_columns
        .iter()
        .map(|c| quote_ident(c.trim(), dialect))
        .collect();
    let target_parts: Vec<String> = fk
        .referenced_table
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|part| quote_ident(part, dialect))
        .collect();
    let mut clause = if fk.name.trim().is_empty() {
        format!(
            "FOREIGN KEY ({}) REFERENCES {} ({})",
            from.join(", "),
            target_parts.join("."),
            to.join(", ")
        )
    } else {
        format!(
            "CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
            quote_ident(fk.name.trim(), dialect),
            from.join(", "),
            target_parts.join("."),
            to.join(", ")
        )
    };
    if let Some(on_update) = fk
        .on_update
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        clause.push_str(&format!(" ON UPDATE {on_update}"));
    }
    if let Some(on_delete) = fk
        .on_delete
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        clause.push_str(&format!(" ON DELETE {on_delete}"));
    }
    Ok(clause)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_create_table_across_dialects() {
        let op = DdlOperationSpec::CreateTable {
            schema: Some("public".into()),
            name: "user\"events".into(),
            columns: vec![
                DdlColumn {
                    name: "id".into(),
                    data_type: "bigint".into(),
                    nullable: false,
                    default_value: None,
                    primary_key: true,
                    auto_increment: true,
                },
                DdlColumn {
                    name: "email".into(),
                    data_type: "text".into(),
                    nullable: false,
                    default_value: None,
                    primary_key: false,
                    auto_increment: false,
                },
            ],
            primary_key: vec!["id".into()],
            indexes: vec![DdlIndex {
                name: "idx_email".into(),
                columns: vec!["email".into()],
                unique: true,
            }],
            foreign_keys: vec![],
        };

        let pg = plan_ddl(&op, Dialect::Postgres).unwrap();
        assert!(!pg.destructive);
        assert_eq!(pg.statements.len(), 2);
        assert!(pg.statements[0].contains("GENERATED BY DEFAULT AS IDENTITY"));
        assert!(pg.statements[0].contains("\"public\".\"user\"\"events\""));
        assert!(pg.statements[1].contains(
            "CREATE UNIQUE INDEX \"idx_email\" ON \"public\".\"user\"\"events\" (\"email\");"
        ));

        let sqlite = plan_ddl(&op, Dialect::Sqlite).unwrap();
        assert!(sqlite.statements[0].contains("INTEGER PRIMARY KEY AUTOINCREMENT"));

        let mysql = plan_ddl(&op, Dialect::Mysql).unwrap();
        assert!(mysql.statements[0].contains("AUTO_INCREMENT"));
        assert!(mysql.statements[0].contains("`public`.`user\"events`"));
    }

    #[test]
    fn flags_destructive_operations_and_sqlite_alter_limits() {
        let drop = plan_ddl(
            &DdlOperationSpec::DropTable {
                path: vec!["main".into(), "items".into()],
                if_exists: true,
            },
            Dialect::Sqlite,
        )
        .unwrap();
        assert!(drop.destructive);
        assert_eq!(
            drop.statements,
            vec!["DROP TABLE IF EXISTS \"main\".\"items\";"]
        );

        let trunc = plan_ddl(
            &DdlOperationSpec::TruncateTable {
                path: vec!["main".into(), "items".into()],
            },
            Dialect::Sqlite,
        )
        .unwrap();
        assert!(trunc.destructive);
        assert_eq!(trunc.statements, vec!["DELETE FROM \"main\".\"items\";"]);

        let unsupported = plan_ddl(
            &DdlOperationSpec::AlterTable {
                path: vec!["main".into(), "items".into()],
                changes: vec![AlterTableChange::AlterColumn {
                    name: "price".into(),
                    data_type: "NUMERIC".into(),
                    nullable: false,
                    default_value: None,
                }],
            },
            Dialect::Sqlite,
        );
        assert!(unsupported.unwrap_err().contains("SQLite does not support"));
    }
}
