//! `dbcored repl`: drive the engine by hand without VS Code.
//!
//! This mode is for humans, so it writes plain text to stdout. It never runs
//! in protocol mode.

use std::io::{self, BufRead, Write};
use std::sync::Arc;

use dbcore_domain::{ConnectConfig, Credentials, SqliteConfig};
use dbcore_engine::{
    DriverRegistry, EngineConfig, ExecTarget, QueryEvent, QueryEventKind, QueryEventSink,
    ResultStore, SessionId, SessionManager, StoreConfig,
};
use dbcore_protocol::Cell;
use tokio::sync::mpsc;

/// Rows printed per result.
const PRINT_ROWS: usize = 200;

const HELP: &str = "\
Commands:
  .open <path>    open (or create) a SQLite database
  .close          close the current session
  .help           show this help
  .quit           exit
Anything else runs as one SQL statement on the open session.";

struct ChannelEvents(mpsc::UnboundedSender<QueryEvent>);

impl QueryEventSink for ChannelEvents {
    fn emit(&self, event: QueryEvent) {
        let _ = self.0.send(event);
    }
}

pub async fn run(registry: DriverRegistry) -> io::Result<()> {
    let results = Arc::new(ResultStore::new(StoreConfig::default()));
    let (tx, mut events) = mpsc::unbounded_channel();
    let engine = SessionManager::new(
        registry,
        results.clone(),
        Arc::new(ChannelEvents(tx)),
        EngineConfig::default(),
    );
    let mut session: Option<SessionId> = None;
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "dbcored {} repl. Type .help for commands.",
        env!("CARGO_PKG_VERSION")
    )?;

    let (line_tx, mut lines) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if line_tx.send(line).is_err() {
                break;
            }
        }
    });

    loop {
        write!(out, "> ")?;
        out.flush()?;
        let Some(line) = lines.recv().await else {
            break;
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match line.split_once(char::is_whitespace).unwrap_or((line, "")) {
            (".quit" | ".exit", _) => break,
            (".help", _) => writeln!(out, "{HELP}")?,
            (".open", path) if !path.trim().is_empty() => {
                if let Some(old) = session.take() {
                    let _ = engine.disconnect(&old).await;
                }
                let config = ConnectConfig::Sqlite(SqliteConfig {
                    path: path.trim().into(),
                    create_if_missing: true,
                    read_only: false,
                });
                match engine.connect(config, Credentials::none()).await {
                    Ok(info) => {
                        writeln!(out, "connected: {}", info.server_version)?;
                        session = Some(info.session_id);
                    }
                    Err(err) => writeln!(out, "error: {err}")?,
                }
            }
            (".close", _) => {
                if let Some(old) = session.take() {
                    let _ = engine.disconnect(&old).await;
                }
            }
            _ if line.starts_with('.') => writeln!(out, "unknown command; try .help")?,
            _ => {
                let Some(id) = &session else {
                    writeln!(out, "no session; use .open <path>")?;
                    continue;
                };
                run_statement(&engine, &results, id, line, &mut events, &mut out).await?;
            }
        }
    }
    engine.disconnect_all().await;
    Ok(())
}

async fn run_statement(
    engine: &SessionManager,
    results: &ResultStore,
    session: &SessionId,
    sql: &str,
    events: &mut mpsc::UnboundedReceiver<QueryEvent>,
    out: &mut impl Write,
) -> io::Result<()> {
    let accepted = match engine.execute_query(session, sql, ExecTarget::Script) {
        Ok(accepted) => accepted,
        Err(err) => return writeln!(out, "error: {err}"),
    };
    while let Some(event) = events.recv().await {
        if event.query_id != accepted.query_id {
            continue;
        }
        match event.kind {
            QueryEventKind::Finished {
                result_id,
                rows,
                rows_affected,
                elapsed,
                truncated,
            } => {
                if let Some(result_id) = result_id {
                    if let Ok(columns) = results.columns(&result_id) {
                        let names: Vec<_> = columns.iter().map(|c| c.name.as_str()).collect();
                        writeln!(out, "{}", names.join("\t"))?;
                    }
                    if let Ok(page) = results.fetch_rows(&result_id, 0, PRINT_ROWS) {
                        for row in &page.rows {
                            let cells: Vec<String> =
                                row.iter().map(|v| render(&Cell::from(v))).collect();
                            writeln!(out, "{}", cells.join("\t"))?;
                        }
                    }
                    results.dispose(&result_id);
                }
                let shown = if rows > PRINT_ROWS as u64 {
                    format!(" (showing {PRINT_ROWS})")
                } else {
                    String::new()
                };
                let truncated = if truncated { ", truncated" } else { "" };
                match rows_affected {
                    Some(n) => writeln!(out, "{n} rows affected in {elapsed:.1?}")?,
                    None => writeln!(out, "{rows} rows{shown}{truncated} in {elapsed:.1?}")?,
                }
                break;
            }
            QueryEventKind::Failed { error, .. } => {
                writeln!(out, "error: {error}")?;
                break;
            }
            _ => {}
        }
    }
    Ok(())
}

fn render(cell: &Cell) -> String {
    match cell {
        Cell::Null => "NULL".into(),
        Cell::Bool(b) => b.to_string(),
        Cell::Int(i) => i.to_string(),
        Cell::Float(f) => f.to_string(),
        Cell::Text(t) => t.clone(),
        Cell::Binary(b) => format!("<binary {} bytes>", b.len),
        Cell::Truncated(t) => format!("{}… <{} bytes>", t.preview, t.len),
    }
}
