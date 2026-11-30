//! Connection configuration and credentials.

use std::fmt;
use std::path::PathBuf;

use secrecy::{ExposeSecret, SecretString};

/// Database engines that Quarry can drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DriverKind {
    Sqlite,
}

impl DriverKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
        }
    }
}

/// Non-secret connection settings. Secrets travel separately in
/// [`Credentials`], so this type is always safe to log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectConfig {
    Sqlite(SqliteConfig),
}

impl ConnectConfig {
    #[must_use]
    pub const fn driver(&self) -> DriverKind {
        match self {
            Self::Sqlite(_) => DriverKind::Sqlite,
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
    }
}
