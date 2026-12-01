//! Maps between wire DTOs and engine/domain types.

use std::time::Duration;

use dbcore_domain::{Capabilities, ConnectConfig, DriverKind, SqliteConfig};
use dbcore_engine::{QueryEvent, QueryEventKind};
use dbcore_protocol as wire;

pub fn connect_config(config: wire::ConnectConfig) -> ConnectConfig {
    match config {
        wire::ConnectConfig::Sqlite(cfg) => ConnectConfig::Sqlite(SqliteConfig {
            path: cfg.path.into(),
            create_if_missing: cfg.create_if_missing.unwrap_or(false),
            read_only: cfg.read_only.unwrap_or(false),
        }),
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
        QueryEventKind::Columns { result_id, columns } => wire::QueryEvent::Columns {
            result_id: result_id.to_string(),
            columns: columns
                .into_iter()
                .map(|c| wire::Column {
                    name: c.name,
                    type_name: c.type_name,
                })
                .collect(),
        },
        QueryEventKind::Progress {
            result_id,
            rows,
            elapsed,
        } => wire::QueryEvent::Progress {
            result_id: result_id.to_string(),
            row_count: rows,
            elapsed_ms: millis(elapsed),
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
        QueryEventKind::Failed { error, elapsed } => wire::QueryEvent::Failed {
            error: wire::QueryError::from(&error),
            elapsed_ms: millis(elapsed),
        },
    };
    wire::QueryEventParams {
        query_id: event.query_id.to_string(),
        event: event_dto,
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
