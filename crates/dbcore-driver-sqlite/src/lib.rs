//! SQLite driver adapter built on rusqlite.
//!
//! rusqlite is synchronous, so every call runs on Tokio's blocking pool and
//! never stalls the async workers that serve `db/cancel` and health pings.

mod backup;
mod connection;
mod error;

pub use crate::backup::{BackupOutcome, BackupProgress, remove_stale_backups, run_sqlite_backup};

use std::time::Duration;

use async_trait::async_trait;
use dbcore_domain::{
    Capabilities, ConnectConfig, Credentials, DatabaseDriver, DbConnection, DbError, DriverKind,
};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, OpenFlags};

use crate::connection::SqliteConnection;
use crate::error::map_error;

/// How long a statement waits for another writer's lock before failing.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Default, Clone, Copy)]
pub struct SqliteDriver;

impl SqliteDriver {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl DatabaseDriver for SqliteDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Sqlite
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            cancel: true,
            transactions: true,
            schemas: false,
            introspection: true,
            editable: true,
        }
    }

    async fn connect(
        &self,
        config: &ConnectConfig,
        _credentials: Credentials,
    ) -> Result<Box<dyn DbConnection>, DbError> {
        let ConnectConfig::Sqlite(cfg) = config else {
            return Err(DbError::internal(format!(
                "the SQLite driver cannot open a {} profile",
                config.driver().as_str()
            )));
        };
        let path = cfg.path.clone();
        let read_only = cfg.read_only;
        let mut flags = OpenFlags::SQLITE_OPEN_NO_MUTEX;
        if cfg.read_only {
            flags |= OpenFlags::SQLITE_OPEN_READ_ONLY;
        } else {
            flags |= OpenFlags::SQLITE_OPEN_READ_WRITE;
            if cfg.create_if_missing {
                flags |= OpenFlags::SQLITE_OPEN_CREATE;
            }
        }

        let conn = tokio::task::spawn_blocking(move || -> Result<Connection, DbError> {
            let mut conn = Connection::open_with_flags(&path, flags).map_err(map_error)?;
            if read_only {
                conn.pragma_update(None, "query_only", true)
                    .map_err(map_error)?;
                conn.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                    AuthAction::Attach { .. } => Authorization::Deny,
                    AuthAction::Pragma {
                        pragma_name,
                        pragma_value: Some(_),
                    } if pragma_name.eq_ignore_ascii_case("query_only") => Authorization::Deny,
                    _ => Authorization::Allow,
                }))
                .map_err(map_error)?;
            }
            conn.busy_timeout(BUSY_TIMEOUT).map_err(map_error)?;
            Ok(conn)
        })
        .await
        .map_err(|_| DbError::internal("the SQLite open task failed"))??;

        tracing::debug!(driver = "sqlite", "connection opened");
        Ok(Box::new(SqliteConnection::new(conn)))
    }
}
