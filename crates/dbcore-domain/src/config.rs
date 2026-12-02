//! Connection configuration and credentials.

use std::fmt;
use std::path::PathBuf;

use secrecy::{ExposeSecret, SecretString};

/// Database engines that Quarry can drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DriverKind {
    Sqlite,
    Postgres,
    Mysql,
}

impl DriverKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
        }
    }
}

/// Non-secret connection settings. Secrets travel separately in
/// [`Credentials`], so this type is always safe to log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectConfig {
    Sqlite(SqliteConfig),
    Postgres(NetworkConfig),
    /// MySQL and MariaDB.
    Mysql(NetworkConfig),
}

impl ConnectConfig {
    #[must_use]
    pub const fn driver(&self) -> DriverKind {
        match self {
            Self::Sqlite(_) => DriverKind::Sqlite,
            Self::Postgres(_) => DriverKind::Postgres,
            Self::Mysql(_) => DriverKind::Mysql,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteConfig {
    pub path: PathBuf,
    /// Create the file when it does not exist. Off by default so a mistyped
    /// path fails instead of silently creating an empty database.
    pub create_if_missing: bool,
    pub read_only: bool,
}

/// Settings for a server reached over TCP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkConfig {
    pub host: String,
    pub port: u16,
    /// Local TCP destination when tunneled. The host still identifies the database for TLS.
    pub forward_address: Option<std::net::SocketAddr>,
    pub user: String,
    /// The database to open. `None` uses the server's default for the user.
    pub database: Option<String>,
    pub tls: TlsConfig,
    pub read_only: bool,
}

/// How a driver secures the connection.
///
/// The modes follow libpq's `sslmode`: only `VerifyCa` and `VerifyFull`
/// authenticate the server. `Prefer` and `Require` encrypt but accept any
/// certificate, so the UI must present them as unauthenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TlsMode {
    /// Plaintext only.
    Disable,
    /// TLS when the server offers it, plaintext otherwise. No verification.
    Prefer,
    /// TLS or fail. No certificate verification.
    Require,
    /// TLS with a certificate chain that verifies against the trust store
    /// (or `ca_file`), without checking the host name.
    VerifyCa,
    /// TLS with full chain and host name verification.
    #[default]
    VerifyFull,
}

impl TlsMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require => "require",
            Self::VerifyCa => "verify-ca",
            Self::VerifyFull => "verify-full",
        }
    }

    /// Whether the server's certificate chain is checked.
    #[must_use]
    pub const fn should_verify_certificate(self) -> bool {
        matches!(self, Self::VerifyCa | Self::VerifyFull)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlsConfig {
    pub mode: TlsMode,
    /// PEM bundle of trusted roots. When set it replaces the platform trust
    /// store for this connection.
    pub ca_file: Option<PathBuf>,
    /// PEM client certificate chain, for mutual TLS.
    pub client_cert_file: Option<PathBuf>,
    /// PEM private key (unencrypted) matching `client_cert_file`.
    pub client_key_file: Option<PathBuf>,
}

/// Secrets supplied per connect. `Debug` never prints the secret.
#[derive(Clone, Default)]
pub struct Credentials {
    password: Option<SecretString>,
}

impl Credentials {
    #[must_use]
    pub const fn none() -> Self {
        Self { password: None }
    }

    #[must_use]
    pub fn with_password(password: SecretString) -> Self {
        Self {
            password: Some(password),
        }
    }

    /// Exposes the password to a driver at the point of use.
    #[must_use]
    pub fn password(&self) -> Option<&str> {
        self.password.as_ref().map(ExposeSecret::expose_secret)
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_never_contains_the_password() {
        let creds = Credentials::with_password(SecretString::from("hunter2-sentinel"));
        let rendered = format!("{creds:?} {creds:#?}");
        assert!(!rendered.contains("hunter2-sentinel"), "{rendered}");
        assert!(rendered.contains("[REDACTED]"));
        assert_eq!(creds.password(), Some("hunter2-sentinel"));
    }

    #[test]
    fn config_debug_is_safe_to_log() {
        let cfg = ConnectConfig::Sqlite(SqliteConfig {
            path: "/tmp/x.db".into(),
            create_if_missing: false,
            read_only: true,
        });
        assert_eq!(cfg.driver(), DriverKind::Sqlite);
        assert!(format!("{cfg:?}").contains("x.db"));

        let pg = ConnectConfig::Postgres(NetworkConfig {
            host: "db.example".into(),
            port: 5432,
            user: "app".into(),
            database: Some("app".into()),
            forward_address: None,
            read_only: false,
            tls: TlsConfig::default(),
        });
        assert_eq!(pg.driver(), DriverKind::Postgres);
        assert_eq!(pg.driver().as_str(), "postgres");
    }

    #[test]
    fn tls_defaults_to_full_verification() {
        let tls = TlsConfig::default();
        assert_eq!(tls.mode, TlsMode::VerifyFull);
        assert!(tls.mode.should_verify_certificate());
        assert!(!TlsMode::Require.should_verify_certificate());
        assert_eq!(TlsMode::VerifyCa.as_str(), "verify-ca");
    }
}
