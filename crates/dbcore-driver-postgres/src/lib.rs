//! PostgreSQL driver adapter built on tokio-postgres and rustls.
//!
//! Each statement is prepared first. When every result column has a known
//! binary encoding, the statement runs on the extended protocol and its
//! values decode with full type fidelity; otherwise it runs on the simple
//! protocol and values arrive as the server's text. Cancellation uses
//! PostgreSQL's cancel request on a separate connection.

mod connection;
mod decode;
mod error;
mod tls;

use std::time::Duration;

use async_trait::async_trait;
use dbcore_domain::{
    Capabilities, ConnectConfig, Credentials, DatabaseDriver, DbConnection, DbError, DriverKind,
    TlsMode,
};
use tokio_postgres::config::SslMode;

use crate::connection::PostgresConnection;
use crate::error::map_error;
use crate::tls::RustlsConnect;

/// Reported to the server as `application_name`.
const APPLICATION_NAME: &str = "Quarry";
const KEEPALIVE_IDLE: Duration = Duration::from_secs(60);

#[derive(Debug, Default, Clone, Copy)]
pub struct PostgresDriver;

impl PostgresDriver {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl DatabaseDriver for PostgresDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Postgres
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            cancel: true,
            transactions: true,
            schemas: true,
            introspection: true,
            editable: false,
        }
    }

    async fn connect(
        &self,
        config: &ConnectConfig,
        credentials: Credentials,
    ) -> Result<Box<dyn DbConnection>, DbError> {
        let ConnectConfig::Postgres(cfg) = config else {
            return Err(DbError::internal(format!(
                "the PostgreSQL driver cannot open a {} profile",
                config.driver().as_str()
            )));
        };
        let mut pg = tokio_postgres::Config::new();
        // A host starting with `/` is a Unix socket directory, as in libpq.
        if let Some(address) = cfg.forward_address {
            pg.host(&cfg.host).hostaddr(address.ip());
        } else if cfg.host.starts_with('/') {
            #[cfg(unix)]
            pg.host_path(&cfg.host);
            #[cfg(not(unix))]
            pg.host(&cfg.host);
        } else {
            pg.host(&cfg.host);
        }
        pg.port(
            cfg.forward_address
                .map_or(cfg.port, |address| address.port()),
        )
        .user(&cfg.user)
        .application_name(APPLICATION_NAME)
        .keepalives(true)
        .keepalives_idle(KEEPALIVE_IDLE)
        .ssl_mode(match cfg.tls.mode {
            TlsMode::Disable => SslMode::Disable,
            TlsMode::Prefer => SslMode::Prefer,
            TlsMode::Require | TlsMode::VerifyCa | TlsMode::VerifyFull => SslMode::Require,
        });
        if let Some(database) = &cfg.database {
            pg.dbname(database);
        }
        if let Some(password) = credentials.password() {
            pg.password(password);
        }

        let tls = RustlsConnect::try_new(&cfg.tls)?;
        let (client, connection) = pg
            .connect(tls.clone())
            .await
            .map_err(|err| map_error(&err, credentials.password()))?;
        let conn = PostgresConnection::start(client, connection, tls, credentials).await?;
        if cfg.read_only {
            conn.set_read_only().await?;
        }
        tracing::debug!(
            driver = "postgres",
            tls = cfg.tls.mode.as_str(),
            "connection opened"
        );
        Ok(Box::new(conn))
    }
}
