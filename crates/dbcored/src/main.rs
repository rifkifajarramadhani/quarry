//! `dbcored`: the Quarry database core sidecar.
//!
//! `dbcored --stdio` serves LSP-framed JSON-RPC on stdin/stdout. stdout
//! carries protocol frames only; logs go to stderr as JSON lines.
//! `dbcored repl` drives the engine by hand for debugging.

mod convert;
mod export;
mod framing;
mod import;
mod jobs;
mod pg_backup;
mod repl;
mod rpc;
mod server;
mod sql_language;
mod ssh;

use std::io::Write as _;
use std::process::ExitCode;
use std::time::Duration;

use dbcore_engine::DriverRegistry;
use tracing_subscriber::EnvFilter;

const USAGE: &str = "\
usage: dbcored --stdio     serve JSON-RPC over stdin/stdout (used by the extension)
       dbcored repl        interactive shell for debugging
       dbcored --version";

/// How long shutdown waits for blocking database work to stop.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--stdio") => run(Mode::Stdio),
        Some("repl") => run(Mode::Repl),
        Some("--version" | "-V") => {
            // Not protocol mode, so plain stdout output is fine here.
            let _ = writeln!(std::io::stdout(), "dbcored {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") => {
            eprintln!("{USAGE}");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Stdio,
    Repl,
}

fn run(mode: Mode) -> ExitCode {
    init_tracing(mode);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("dbcored: cannot start the async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    let code = runtime.block_on(async {
        let registry = registry();
        match mode {
            Mode::Stdio => server::serve(tokio::io::stdin(), tokio::io::stdout(), registry).await,
            Mode::Repl => match repl::run(registry).await {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("dbcored repl: {err}");
                    1
                }
            },
        }
    });
    // Blocking driver work (a SQLite statement) may still be unwinding after
    // a cancel; never let it hold the process open indefinitely.
    runtime.shutdown_timeout(SHUTDOWN_GRACE);
    ExitCode::from(code)
}

/// Registers the drivers compiled into this build.
fn registry() -> DriverRegistry {
    #[cfg_attr(
        not(any(feature = "sqlite", feature = "postgres", feature = "mysql")),
        allow(unused_mut)
    )]
    let mut registry = DriverRegistry::new();
    #[cfg(feature = "sqlite")]
    registry.register(std::sync::Arc::new(
        dbcore_driver_sqlite::SqliteDriver::new(),
    ));
    #[cfg(feature = "postgres")]
    registry.register(std::sync::Arc::new(
        dbcore_driver_postgres::PostgresDriver::new(),
    ));
    #[cfg(feature = "mysql")]
    registry.register(std::sync::Arc::new(dbcore_driver_mysql::MysqlDriver));
    registry
}

/// Logs go to stderr, filtered by `RUST_LOG` (the extension sets it from
/// `dbclient.core.logLevel`). Protocol mode logs JSON lines.
fn init_tracing(mode: Mode) {
    let filter = match mode {
        Mode::Stdio => {
            std::panic::set_hook(Box::new(|_| tracing::error!("core task panicked")));
            let configured = std::env::var("RUST_LOG").unwrap_or_default();
            let level = match configured.as_str() {
                "error" | "warn" | "info" | "debug" | "trace" => configured.as_str(),
                _ => "info",
            };
            // Third-party trace messages may contain protocol data.
            EnvFilter::new(format!(
                "off,dbcored={level},dbcore_engine={level},dbcore_driver_sqlite={level},dbcore_driver_postgres={level},dbcore_driver_mysql={level}"
            ))
        }
        Mode::Repl => EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
    };
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    match mode {
        Mode::Stdio => builder.json().with_current_span(false).init(),
        Mode::Repl => builder.with_ansi(false).init(),
    }
}
