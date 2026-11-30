//! Use cases: sessions, query execution, and result storage.
//!
//! The engine depends only on domain ports. It never imports a driver crate
//! or a transport type, so it can back a CLI or desktop app as well as the
//! VS Code sidecar.

mod error;
mod events;
mod ids;
mod registry;
mod result_store;
mod session;

pub use error::EngineError;
pub use events::{PROGRESS_INTERVAL, QueryEvent, QueryEventKind, QueryEventSink};
pub use ids::{QueryId, ResultId, SessionId};
pub use registry::DriverRegistry;
pub use result_store::{DEFAULT_CHUNK_ROWS, Page, ResultStore};
pub use session::{
    EngineConfig, ExecTarget, ExecuteAccepted, PreparedExecution, SessionInfo, SessionManager,
};
