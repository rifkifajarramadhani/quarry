//! Drivers available in this build, registered by the binary at startup.

use std::collections::HashMap;
use std::sync::Arc;

use dbcore_domain::{DatabaseDriver, DriverKind};

#[derive(Default, Clone)]
pub struct DriverRegistry {
    drivers: HashMap<DriverKind, Arc<dyn DatabaseDriver>>,
}

impl DriverRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, driver: Arc<dyn DatabaseDriver>) {
        self.drivers.insert(driver.kind(), driver);
    }

    #[must_use]
    pub fn get(&self, kind: DriverKind) -> Option<Arc<dyn DatabaseDriver>> {
        self.drivers.get(&kind).cloned()
    }

    /// Registered driver kinds in a stable order.
    #[must_use]
    pub fn kinds(&self) -> Vec<DriverKind> {
        let mut kinds: Vec<_> = self.drivers.keys().copied().collect();
        kinds.sort_by_key(|k| k.as_str());
        kinds
    }
}

impl std::fmt::Debug for DriverRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DriverRegistry")
            .field("kinds", &self.kinds())
            .finish()
    }
}
