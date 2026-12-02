//! Maps between wire DTOs and engine/domain types.

use std::path::PathBuf;
use std::time::Duration;

use dbcore_domain::{
    Capabilities, ConnectConfig, DriverKind, NetworkConfig, NoticeSeverity, SqliteConfig,
    TlsConfig, TlsMode,
};
use dbcore_engine::{QueryEvent, QueryEventKind, StatementKind};
use dbcore_protocol as wire;

pub fn connect_config(config: wire::ConnectConfig) -> ConnectConfig {
    match config {
        wire::ConnectConfig::Sqlite(cfg) => ConnectConfig::Sqlite(SqliteConfig {
            path: cfg.path.into(),
            create_if_missing: cfg.create_if_missing.unwrap_or(false),
            read_only: cfg.read_only.unwrap_or(false),
        }),
        wire::ConnectConfig::Postgres(cfg) => ConnectConfig::Postgres(network_config(cfg)),
        wire::ConnectConfig::Mysql(cfg) => ConnectConfig::Mysql(network_config(cfg)),
    }
}

fn network_config(cfg: wire::NetworkConnectConfig) -> NetworkConfig {
    let tls = cfg.tls.map_or_else(TlsConfig::default, |tls| TlsConfig {
        mode: match tls.mode {
            wire::TlsMode::Disable => TlsMode::Disable,
            wire::TlsMode::Prefer => TlsMode::Prefer,
            wire::TlsMode::Require => TlsMode::Require,
            wire::TlsMode::VerifyCa => TlsMode::VerifyCa,
            wire::TlsMode::VerifyFull => TlsMode::VerifyFull,
        },
        ca_file: tls.ca_file.map(PathBuf::from),
        client_cert_file: tls.client_cert_file.map(PathBuf::from),
        client_key_file: tls.client_key_file.map(PathBuf::from),
    });
    NetworkConfig {
        host: cfg.host,
        port: cfg.port,
        user: cfg.user,
        database: cfg.database.filter(|d| !d.is_empty()),
        forward_address: None,
        read_only: cfg.read_only.unwrap_or(false),
        tls,
    }
}

pub const fn driver_name(kind: DriverKind) -> wire::DriverName {
    match kind {
        DriverKind::Sqlite => wire::DriverName::Sqlite,
        DriverKind::Postgres => wire::DriverName::Postgres,
        DriverKind::Mysql => wire::DriverName::Mysql,
    }
}

pub const fn capabilities(caps: Capabilities) -> wire::Capabilities {
    wire::Capabilities {
        cancel: caps.cancel,
        transactions: caps.transactions,
        schemas: caps.schemas,
        introspection: caps.introspection,
        editable: caps.editable,
    }
}

pub fn query_event(event: QueryEvent) -> wire::QueryEventParams {
    let event_dto = match event.kind {
        QueryEventKind::Started => wire::QueryEvent::Started {},
        QueryEventKind::StatementStarted { statement, kind } => {
            wire::QueryEvent::StatementStarted {
                statement_index: index(statement),
                statement_kind: statement_kind(kind),
            }
        }
        QueryEventKind::Columns {
            statement,
            result_id,
            columns,
        } => wire::QueryEvent::Columns {
            result_id: result_id.to_string(),
            columns: columns
                .into_iter()
                .map(|c| wire::Column {
                    name: c.name,
                    type_name: c.type_name,
                    nullable: c.nullable,
                    is_primary_key: c.is_primary_key,
                })
                .collect(),
            statement_index: index(statement),
        },
        QueryEventKind::Progress {
            statement,
            result_id,
            rows,
            elapsed,
        } => wire::QueryEvent::Progress {
            result_id: result_id.to_string(),
            row_count: rows,
            elapsed_ms: millis(elapsed),
            statement_index: index(statement),
        },
        QueryEventKind::Notice { statement, notice } => wire::QueryEvent::Notice {
            statement_index: index(statement),
            notice: wire::Notice {
                severity: match notice.severity {
                    NoticeSeverity::Info => wire::NoticeSeverity::Info,
                    NoticeSeverity::Warning => wire::NoticeSeverity::Warning,
                },
                message: notice.message,
                sqlstate: notice.sqlstate,
            },
        },
        QueryEventKind::StatementDone {
            statement,
            result_id,
            rows,
            rows_affected,
            elapsed,
            truncated,
            error,
        } => wire::QueryEvent::StatementDone {
            statement_index: index(statement),
            result_id: result_id.map(|id| id.to_string()),
            row_count: rows,
            rows_affected,
            elapsed_ms: millis(elapsed),
            truncated,
            error: error.as_ref().map(wire::QueryError::from),
        },
        QueryEventKind::Finished {
            result_id,
            rows,
            rows_affected,
            elapsed,
            truncated,
        } => wire::QueryEvent::Finished {
            result_id: result_id.map(|id| id.to_string()),
            row_count: rows,
            rows_affected,
            elapsed_ms: millis(elapsed),
            truncated,
        },
        QueryEventKind::Failed {
            error,
            elapsed,
            statement,
        } => wire::QueryEvent::Failed {
            error: wire::QueryError::from(&error),
            elapsed_ms: millis(elapsed),
            statement_index: statement.map(index),
        },
    };
    wire::QueryEventParams {
        query_id: event.query_id.to_string(),
        event: event_dto,
    }
}

const fn statement_kind(kind: StatementKind) -> wire::StatementKind {
    match kind {
        StatementKind::Select => wire::StatementKind::Select,
        StatementKind::Dml => wire::StatementKind::Dml,
        StatementKind::Ddl => wire::StatementKind::Ddl,
        StatementKind::Tx => wire::StatementKind::Tx,
        StatementKind::Unknown => wire::StatementKind::Unknown,
    }
}

/// Statement indexes fit in `u32`: a script cannot hold four billion
/// statements in a JSON message.
fn index(statement: usize) -> u32 {
    u32::try_from(statement).unwrap_or(u32::MAX)
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub fn schema_node(node: dbcore_domain::SchemaNode) -> wire::SchemaNode {
    use dbcore_domain::SchemaNodeKind as Kind;
    let kind = match node.kind {
        Kind::Database => wire::SchemaNodeKind::Database,
        Kind::Schema => wire::SchemaNodeKind::Schema,
        Kind::Table => wire::SchemaNodeKind::Table,
        Kind::View => wire::SchemaNodeKind::View,
        Kind::Column => wire::SchemaNodeKind::Column,
        Kind::Index => wire::SchemaNodeKind::Index,
        Kind::ForeignKey => wire::SchemaNodeKind::ForeignKey,
        Kind::Trigger => wire::SchemaNodeKind::Trigger,
    };
    wire::SchemaNode {
        kind,
        name: node.name,
        detail: node.detail,
        has_children: node.has_children,
    }
}
