//! Opaque identifiers handed to clients.
//!
//! IDs are random rather than sequential, so an ID from a crashed core cannot
//! collide with an ID issued after a restart.

use std::fmt;

macro_rules! opaque_id {
    ($(#[$meta:meta])* $name:ident, $prefix:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            #[must_use]
            pub fn generate() -> Self {
                Self(format!(concat!($prefix, "-{}"), uuid::Uuid::new_v4().simple()))
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

opaque_id!(
    /// One open database session.
    SessionId,
    "s"
);
opaque_id!(
    /// One `db/execute` call.
    QueryId,
    "q"
);
opaque_id!(
    /// One stored result set.
    ResultId,
    "r"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_prefixed_and_unique() {
        let a = QueryId::generate();
        let b = QueryId::generate();
        assert!(a.as_str().starts_with("q-"));
        assert_ne!(a, b);
        assert!(ResultId::generate().to_string().starts_with("r-"));
    }
}
