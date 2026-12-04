//! Drives the real `dbcored --stdio` binary. Every stdout byte must parse as
//! a framed JSON-RPC message, logs must stay on stderr, and secrets must
//! never reach the logs.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const SECRET: &str = "sentinel-secret-7f3a";
const TIMEOUT: Duration = Duration::from_secs(10);

enum StdoutItem {
    Message(Value),
    /// Bytes that were not a well-formed frame.
    Corrupt(String),
    Eof,
}

struct Core {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Receiver<StdoutItem>,
    stderr: Arc<Mutex<String>>,
    pending: Vec<Value>,
    next_id: u64,
}

impl Core {
    fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_dbcored"))
            .arg("--stdio")
            .env("RUST_LOG", "trace")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn dbcored");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout");
        let stderr_pipe = child.stderr.take().expect("stderr");

        let (tx, rx) = mpsc::channel();
        thread::spawn(move || read_frames(stdout, &tx));
        let stderr = Arc::new(Mutex::new(String::new()));
        let sink = stderr.clone();
        thread::spawn(move || {
            for line in BufReader::new(stderr_pipe).lines().map_while(Result::ok) {
                let mut log = sink.lock().expect("stderr lock");
                log.push_str(&line);
                log.push('\n');
            }
        });
        Self {
            child,
            stdin,
            stdout: rx,
            stderr,
            pending: Vec::new(),
            next_id: 1,
        }
    }

    fn send(&mut self, message: &Value) {
        let body = serde_json::to_vec(message).expect("encode");
        let stdin = self.stdin.as_mut().expect("stdin open");
        write!(stdin, "Content-Length: {}\r\n\r\n", body.len()).expect("write header");
        stdin.write_all(&body).expect("write body");
        stdin.flush().expect("flush");
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Sends a request and returns the whole response object.
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.wait(|m| m.get("id") == Some(&json!(id)) && m.get("method").is_none())
    }

    fn result(&mut self, method: &str, params: Value) -> Value {
        let response = self.call(method, params);
        assert!(
            response.get("error").is_none(),
            "{method} failed: {response}"
        );
        response["result"].clone()
    }

    fn error_code(&mut self, method: &str, params: Value) -> String {
        let response = self.call(method, params);
        response["error"]["data"]["code"]
            .as_str()
            .unwrap_or_else(|| panic!("{method} should fail: {response}"))
            .to_owned()
    }

    fn wait(&mut self, pred: impl Fn(&Value) -> bool) -> Value {
        if let Some(pos) = self.pending.iter().position(&pred) {
            return self.pending.remove(pos);
        }
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.stdout.recv_timeout(left) {
                Ok(StdoutItem::Message(m)) if pred(&m) => return m,
                Ok(StdoutItem::Message(m)) => self.pending.push(m),
                Ok(StdoutItem::Corrupt(why)) => panic!("stdout corrupted: {why}"),
                Ok(StdoutItem::Eof) => panic!("dbcored closed stdout early"),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                    panic!("timed out; stderr:\n{}", self.stderr.lock().expect("lock"))
                }
            }
        }
    }

    /// Waits for the final `finished` or `failed` event of a query.
    fn outcome(&mut self, query_id: &str) -> Value {
        let query_id = query_id.to_owned();
        self.wait(move |m| {
            m["method"] == "db/queryEvent"
                && m["params"]["queryId"] == query_id.as_str()
                && matches!(m["params"]["kind"].as_str(), Some("finished" | "failed"))
        })["params"]
            .clone()
    }

    fn initialize(&mut self) -> Value {
        self.initialize_with(json!({"protocolVersion": 1}))
    }

    fn initialize_with(&mut self, options: Value) -> Value {
        let result = self.result(
            "initialize",
            json!({
                "processId": null,
                "capabilities": {},
                "initializationOptions": options
            }),
        );
        self.notify("initialized", json!({}));
        result
    }

    /// Closes stdin and returns the exit code plus every remaining stdout
    /// message, failing on any corrupt byte.
    fn finish(mut self) -> (i32, Vec<Value>) {
        drop(self.stdin.take());
        let mut rest = std::mem::take(&mut self.pending);
        loop {
            match self.stdout.recv_timeout(TIMEOUT) {
                Ok(StdoutItem::Message(m)) => rest.push(m),
                Ok(StdoutItem::Corrupt(why)) => panic!("stdout corrupted: {why}"),
                Ok(StdoutItem::Eof) => break,
                Err(_) => panic!("stdout never closed"),
            }
        }
        let status = self.child.wait().expect("wait for exit");
        (status.code().unwrap_or(-1), rest)
    }

    fn stderr(&self) -> String {
        self.stderr.lock().expect("lock").clone()
    }
}

/// Strictly parses stdout: only `Content-Length` frames carrying JSON-RPC.
fn read_frames(stdout: impl Read, tx: &mpsc::Sender<StdoutItem>) {
    let mut reader = BufReader::new(stdout);
    loop {
        let mut header = String::new();
        match reader.read_line(&mut header) {
            Ok(0) => {
                let _ = tx.send(StdoutItem::Eof);
                return;
            }
            Ok(_) => {}
            Err(e) => {
                let _ = tx.send(StdoutItem::Corrupt(format!("read error: {e}")));
                return;
            }
        }
        let Some(length) = header
            .strip_prefix("Content-Length: ")
            .and_then(|v| v.strip_suffix("\r\n"))
            .and_then(|v| v.parse::<usize>().ok())
        else {
            let _ = tx.send(StdoutItem::Corrupt(format!("bad header {header:?}")));
            return;
        };
        let mut blank = String::new();
        if reader.read_line(&mut blank).is_err() || blank != "\r\n" {
            let _ = tx.send(StdoutItem::Corrupt(format!(
                "missing blank line, got {blank:?}"
            )));
            return;
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            let _ = tx.send(StdoutItem::Corrupt("truncated body".into()));
            return;
        }
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) if value["jsonrpc"] == "2.0" => {
                let _ = tx.send(StdoutItem::Message(value));
            }
            _ => {
                let _ = tx.send(StdoutItem::Corrupt(
                    String::from_utf8_lossy(&body).into_owned(),
                ));
                return;
            }
        }
    }
}

#[test]
fn round_trips_a_query_with_pure_stdout_and_redacted_logs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("rpc.db");
    let mut core = Core::spawn();

    let started = Instant::now();
    let init = core.initialize();
    let init_latency = started.elapsed();
    assert_eq!(init["protocolVersion"], 1);
    // The driver list follows the Cargo features this build enabled.
    let mut drivers = Vec::new();
    if cfg!(feature = "mysql") {
        drivers.push("mysql");
    }
    if cfg!(feature = "postgres") {
        drivers.push("postgres");
    }
    if cfg!(feature = "sqlite") {
        drivers.push("sqlite");
    }
    assert_eq!(init["drivers"], json!(drivers));
    assert_eq!(init["serverInfo"]["name"], "dbcored");
    assert!(
        init_latency < Duration::from_millis(500),
        "initialize took {init_latency:?}"
    );

    let connect = core.result(
        "db/connect",
        json!({
            "profileId": "test",
            "config": {"driver": "sqlite", "path": db, "createIfMissing": true},
            "secret": SECRET
        }),
    );
    let session = connect["sessionId"]
        .as_str()
        .expect("session id")
        .to_owned();
    assert!(
        connect["serverVersion"]
            .as_str()
            .unwrap_or("")
            .starts_with("SQLite")
    );

    let create = core.result(
        "db/execute",
        json!({"sessionId": session, "sql": "CREATE TABLE t (x INTEGER)"}),
    );
    assert!(
        !core
            .pending
            .iter()
            .any(|frame| frame["params"]["queryId"] == create["queryId"]),
        "query events must follow the execute response"
    );
    let outcome = core.outcome(create["queryId"].as_str().expect("query id"));
    assert_eq!(outcome["kind"], "finished", "{outcome}");

    let tables = core.result("db/introspect", json!({"sessionId": session, "path": []}));
    assert!(tables.as_array().expect("table list").iter().any(|node| {
        node["name"] == "t" && node["kind"] == "table" && node["hasChildren"] == true
    }));

    // Cursor execution picks the statement under the cursor. "é" before the
    // cursor makes UTF-16 and byte offsets differ.
    let script = "INSERT INTO t VALUES (1), (2), (3);\n-- é\nSELECT x, 'é' AS e FROM t ORDER BY x;";
    let spans = core.result("db/split", json!({"driver": "sqlite", "sql": script}));
    let spans = spans.as_array().expect("split ranges");
    assert_eq!(spans.len(), 2);
    let start = spans[1]["start"].as_u64().expect("start") as usize;
    let end = spans[1]["end"].as_u64().expect("end") as usize;
    let source: Vec<_> = script.encode_utf16().collect();
    assert!(
        String::from_utf16_lossy(&source[start..end])
            .ends_with("SELECT x, 'é' AS e FROM t ORDER BY x")
    );
    let insert_end = u32::try_from(script.find(';').expect("semicolon")).expect("fits");
    let insert = core.result(
        "db/execute",
        json!({"sessionId": session, "sql": script, "cursorOffset": 3}),
    );
    assert_eq!(
        insert["statementRange"],
        json!({"start": 0, "end": insert_end})
    );
    let outcome = core.outcome(insert["queryId"].as_str().expect("query id"));
    assert_eq!(outcome["rowsAffected"], 3, "{outcome}");

    let select_cursor = u32::try_from(script.encode_utf16().count() - 3).expect("fits");
    let select = core.result(
        "db/execute",
        json!({"sessionId": session, "sql": script, "cursorOffset": select_cursor}),
    );
    let range = &select["statementRange"];
    let start = usize::try_from(range["start"].as_u64().expect("start")).expect("fits");
    let end = usize::try_from(range["end"].as_u64().expect("end")).expect("fits");
    let utf16: Vec<u16> = script.encode_utf16().collect();
    assert_eq!(
        String::from_utf16_lossy(&utf16[start..end]),
        "SELECT x, 'é' AS e FROM t ORDER BY x"
    );
    let outcome = core.outcome(select["queryId"].as_str().expect("query id"));
    assert_eq!(outcome["kind"], "finished", "{outcome}");
    assert_eq!(outcome["rowCount"], 3);
    let result_id = outcome["resultId"].as_str().expect("result id").to_owned();

    let page = core.result(
        "db/fetchRows",
        json!({"resultId": result_id, "offset": 1, "limit": 2}),
    );
    assert_eq!(page["rows"], json!([[2, "é"], [3, "é"]]));
    assert_eq!(page["totalKnown"], 3);
    assert_eq!(page["complete"], true);

    // The page limit is enforced at the RPC boundary.
    assert_eq!(
        core.error_code(
            "db/fetchRows",
            json!({"resultId": result_id, "offset": 0, "limit": 2001})
        ),
        "INVALID_PARAMS"
    );
    // Without a cursor, every statement runs in order with its own result.
    let script = core.result(
        "db/execute",
        json!({"sessionId": session, "sql": "SELECT 1; SELECT 'é', 2"}),
    );
    assert_eq!(
        script["statements"],
        json!([{"start": 0, "end": 8}, {"start": 10, "end": 23}])
    );
    let script_id = script["queryId"].as_str().expect("query id").to_owned();
    let outcome = core.outcome(&script_id);
    assert_eq!(outcome["kind"], "finished", "{outcome}");
    let done: Vec<Value> = core
        .pending
        .iter()
        .filter(|m| {
            m["params"]["queryId"] == script_id.as_str() && m["params"]["kind"] == "statementDone"
        })
        .map(|m| m["params"].clone())
        .collect();
    assert_eq!(done.len(), 2, "{done:?}");
    assert_eq!(done[1]["statementIndex"], 1);
    assert_ne!(done[0]["resultId"], done[1]["resultId"]);
    assert!(
        core.pending
            .iter()
            .any(|m| m["params"]["queryId"] == script_id.as_str()
                && m["params"]["kind"] == "statementStarted"
                && m["params"]["statementKind"] == "select")
    );
    assert_eq!(
        core.error_code(
            "db/execute",
            json!({"sessionId": "s-missing", "sql": "SELECT 1"})
        ),
        "SESSION_LOST"
    );
    assert_eq!(core.error_code("db/nope", json!({})), "METHOD_NOT_FOUND");

    // Cancelling an unknown or finished query is a no-op.
    core.result("db/cancel", json!({"queryId": "q-unknown"}));

    core.notify("db/disposeResult", json!({"resultId": result_id}));
    assert_eq!(
        core.error_code(
            "db/fetchRows",
            json!({"resultId": result_id, "offset": 0, "limit": 1})
        ),
        "NOT_FOUND"
    );

    let failing = core.result(
        "db/execute",
        json!({"sessionId": session, "sql": "SELEC 1"}),
    );
    let outcome = core.outcome(failing["queryId"].as_str().expect("query id"));
    assert_eq!(outcome["error"]["code"], "SQL_ERROR");
    assert_eq!(outcome["error"]["position"], 1);

    core.result("db/ping", json!({}));
    core.result("db/disconnect", json!({"sessionId": session}));
    core.result("db/disconnect", json!({"sessionId": session}));
    assert!(core.call("shutdown", Value::Null)["result"].is_null());
    core.notify("exit", Value::Null);

    let stderr = core.stderr();
    let (code, _rest) = core.finish();
    assert_eq!(code, 0, "orderly exit after shutdown");

    assert!(!stderr.contains(SECRET), "a secret reached the logs");
    assert!(!stderr.contains("ORDER BY"), "SQL text reached the logs");
    assert!(stderr.contains("initialized"));
    for line in stderr.lines() {
        assert!(
            serde_json::from_str::<Value>(line).is_ok(),
            "non-JSON log line: {line}"
        );
    }
}

#[test]
fn guards_initialization_and_protocol_version() {
    let mut core = Core::spawn();
    let early = core.call("db/ping", json!({}));
    assert_eq!(early["error"]["code"], -32002, "{early}");

    let wrong = core.call(
        "initialize",
        json!({"capabilities": {}, "initializationOptions": {"protocolVersion": 999}}),
    );
    assert_eq!(wrong["error"]["data"]["code"], "UNSUPPORTED_PROTOCOL");

    core.initialize();
    assert_eq!(
        core.call("initialize", json!({}))["error"]["code"],
        -32600,
        "initialize twice"
    );

    // Garbage JSON gets a parse error, not a crash.
    let body = b"{not json";
    let stdin = core.stdin.as_mut().expect("stdin");
    write!(stdin, "Content-Length: {}\r\n\r\n", body.len()).expect("header");
    stdin.write_all(body).expect("body");
    stdin.flush().expect("flush");
    let parse_error = core.wait(|m| m["error"]["code"] == -32700);
    assert!(parse_error["id"].is_null());
    core.result("db/ping", json!({}));

    // EOF without shutdown exits non-zero, per LSP.
    let (code, _) = core.finish();
    assert_eq!(code, 1);
}

#[test]
fn cancel_stops_a_running_sqlite_query() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut core = Core::spawn();
    core.initialize();
    let connect = core.result(
        "db/connect",
        json!({
            "profileId": "cancel",
            "config": {"driver": "sqlite", "path": dir.path().join("c.db"), "createIfMissing": true}
        }),
    );
    let session = connect["sessionId"].as_str().expect("session").to_owned();

    let endless = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) \
                   SELECT x FROM c WHERE x < 0";
    let exec = core.result("db/execute", json!({"sessionId": session, "sql": endless}));
    let query = exec["queryId"].as_str().expect("query").to_owned();
    let q = query.clone();
    core.wait(move |m| m["params"]["queryId"] == q.as_str() && m["params"]["kind"] == "started");
    thread::sleep(Duration::from_millis(100));

    let schema_started = Instant::now();
    assert_eq!(
        core.result("db/introspect", json!({"sessionId": session, "path": []})),
        json!([])
    );
    assert!(schema_started.elapsed() < Duration::from_secs(2));

    let cancelled_at = Instant::now();
    core.result("db/cancel", json!({"queryId": query}));
    core.result("db/cancel", json!({"queryId": query}));
    let outcome = core.outcome(&query);
    assert_eq!(outcome["error"]["code"], "CANCELLED", "{outcome}");
    assert!(cancelled_at.elapsed() < Duration::from_secs(2));

    let after = core.result(
        "db/execute",
        json!({"sessionId": session, "sql": "SELECT 1"}),
    );
    let outcome = core.outcome(after["queryId"].as_str().expect("query"));
    assert_eq!(outcome["kind"], "finished");

    core.call("shutdown", Value::Null);
    core.notify("exit", Value::Null);
    assert_eq!(core.finish().0, 0);
}

#[test]
fn cuts_large_cells_in_pages_and_serves_them_whole() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut core = Core::spawn();
    core.initialize_with(json!({
        "protocolVersion": 1,
        "globalStoragePath": dir.path(),
        "maxMemoryMb": 1
    }));
    let connect = core.result(
        "db/connect",
        json!({
            "profileId": "cells",
            "config": {"driver": "sqlite", "path": dir.path().join("cells.db"), "createIfMissing": true}
        }),
    );
    let session = connect["sessionId"]
        .as_str()
        .expect("session id")
        .to_owned();
    let query = core.result(
        "db/execute",
        json!({
            "sessionId": session,
            "sql": "SELECT 1 AS id, printf('%.*c', 100000, 'x') AS big, x'00ff' AS blob"
        }),
    );
    let outcome = core.outcome(query["queryId"].as_str().expect("query id"));
    let result_id = outcome["resultId"].as_str().expect("result id").to_owned();

    let legacy_page = core.result(
        "db/fetchRows",
        json!({"resultId": result_id, "offset": 0, "limit": 10}),
    );
    assert!(legacy_page["rows"][0][1].is_string());
    let page = core.result(
        "db/fetchRows",
        json!({"resultId": result_id, "offset": 0, "limit": 10, "structuredPreviews": true}),
    );
    let big = &page["rows"][0][1];
    assert_eq!(big["truncated"], true);
    assert_eq!(big["len"], 100_000);
    assert_eq!(big["preview"].as_str().map(str::len), Some(64 * 1024));
    assert_eq!(page["rows"][0][2], json!({"len": 2, "previewHex": "00ff"}));

    let json_file = dir.path().join("rows.json");
    let outcome = core.result(
        "db/export",
        json!({"resultId": result_id, "format": "json", "targetPath": json_file}),
    );
    assert_eq!(outcome["rowsWritten"], 1);
    let saved: Value = serde_json::from_slice(&std::fs::read(json_file).expect("export file"))
        .expect("export JSON");
    assert_eq!(saved["columns"], json!(["id", "big", "blob"]));
    assert_eq!(saved["rows"][0][1].as_str().map(str::len), Some(100_000));
    assert_eq!(saved["rows"][0][2], "00ff");

    for (format, prefix, suffix) in [
        ("csv", "id,big,blob\r\n1,", ",00ff\r\n"),
        ("sql", "-- Exported SQL.", ", X'00ff');\nCOMMIT;\n"),
    ] {
        let file = dir.path().join(format!("rows.{format}"));
        let outcome = core.result(
            "db/export",
            json!({"resultId": result_id, "format": format, "targetPath": file}),
        );
        assert_eq!(outcome["rowsWritten"], 1);
        let saved = std::fs::read_to_string(file).expect("export file");
        assert!(saved.starts_with(prefix));
        assert!(saved.ends_with(suffix));
    }

    let cell = core.result(
        "db/fetchCell",
        json!({"resultId": result_id, "row": 0, "column": 1}),
    );
    assert_eq!(cell["cell"]["text"].as_str().map(str::len), Some(100_000));
    assert_eq!(cell["cell"]["truncated"], false);
    let blob = core.result(
        "db/fetchCell",
        json!({"resultId": result_id, "row": 0, "column": 2}),
    );
    assert_eq!(
        blob["cell"],
        json!({"text": "00ff", "binary": true, "len": 2, "truncated": false})
    );
    assert_eq!(
        core.error_code(
            "db/fetchCell",
            json!({"resultId": result_id, "row": 5, "column": 0})
        ),
        "INVALID_PARAMS"
    );

    assert!(core.call("shutdown", Value::Null)["result"].is_null());
    core.notify("exit", Value::Null);
    let (code, _rest) = core.finish();
    assert_eq!(code, 0);
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_cancel_rpc_stops_server_work() {
    network_cancel_rpc(
        "postgres",
        "QUARRY_TEST_POSTGRES_URL",
        "SELECT pg_sleep(60), 'quarry-rpc-cancel'",
        "SELECT COUNT(*) FROM pg_stat_activity WHERE pid <> pg_backend_pid()          AND state = 'active' AND query LIKE '%quarry-rpc-cancel%'",
    );
}

#[cfg(feature = "mysql")]
#[test]
fn mysql_cancel_rpc_stops_server_work() {
    network_cancel_rpc(
        "mysql",
        "QUARRY_TEST_MYSQL_URL",
        "SELECT SLEEP(60), 'quarry-rpc-cancel'",
        "SELECT COUNT(*) FROM information_schema.PROCESSLIST          WHERE ID <> CONNECTION_ID() AND COMMAND = 'Execute' AND INFO LIKE '%quarry-rpc-cancel%'",
    );
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_completion_follows_session_search_path() {
    let Some((config, secret)) = network_fixture("postgres", "QUARRY_TEST_POSTGRES_URL") else {
        return;
    };
    let mut core = Core::spawn();
    core.initialize();
    let session = core.result(
        "db/connect",
        json!({
            "profileId": "completion-search-path", "config": config, "secret": secret,
        }),
    )["sessionId"]
        .clone();
    let execute = |core: &mut Core, sql: &str| {
        let execution = core.result("db/execute", json!({"sessionId": session, "sql": sql}));
        let outcome = core.outcome(execution["queryId"].as_str().expect("query ID"));
        assert_eq!(outcome["kind"], "finished", "{outcome}");
    };
    execute(
        &mut core,
        "CREATE SCHEMA quarry_completion_first; CREATE SCHEMA quarry_completion_second;
        CREATE TABLE quarry_completion_first.completion_fixture (first_only integer);
        CREATE TABLE quarry_completion_second.completion_fixture (second_only text);
        SET search_path TO quarry_completion_second, quarry_completion_first",
    );
    let uri = "file:///search-path.sql";
    core.notify("textDocument/didOpen", json!({"textDocument": {
        "uri": uri, "languageId": "sql", "version": 1, "text": "SELECT q. FROM completion_fixture q"
    }}));
    core.notify(
        "db/bindDocument",
        json!({"uri": uri, "binding": {
            "driver": "postgres", "sessionId": session
        }}),
    );
    let request = json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 9}});
    let assert_column = |core: &mut Core, expected: &str| {
        let result = core.result("textDocument/completion", request.clone());
        let labels = result
            .as_array()
            .expect("completion list")
            .iter()
            .filter_map(|item| item["label"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(labels, [expected]);
    };
    assert_column(&mut core, "second_only");
    execute(
        &mut core,
        "BEGIN; SET LOCAL search_path TO quarry_completion_first",
    );
    assert_column(&mut core, "first_only");
    execute(&mut core, "ROLLBACK");
    assert_column(&mut core, "second_only");
    execute(
        &mut core,
        "DROP SCHEMA quarry_completion_first CASCADE; DROP SCHEMA quarry_completion_second CASCADE",
    );
    core.call("shutdown", Value::Null);
    core.notify("exit", Value::Null);
    assert_eq!(core.finish().0, 0);
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
fn network_fixture(driver: &str, env: &str) -> Option<(Value, String)> {
    let Ok(url) = std::env::var(env) else {
        assert!(
            std::env::var_os("QUARRY_REQUIRE_DATABASES").is_none(),
            "{env} must point to a disposable server"
        );
        return None;
    };
    let (_, url) = url.split_once("://").expect("URL scheme");
    let (auth, location) = url.rsplit_once('@').expect("URL credentials");
    let (user, secret) = auth.split_once(':').expect("URL password");
    let (authority, database) = location.split_once('/').expect("URL database");
    let (host, port) = authority.rsplit_once(':').expect("URL port");
    let port: u16 = port.parse().expect("numeric port");
    Some((
        json!({"driver": driver, "host": host, "port": port, "user": user,
                 "database": database, "tls": {"mode": "disable"}}),
        secret.to_owned(),
    ))
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
fn network_cancel_rpc(driver: &str, env: &str, sql: &str, observer_sql: &str) {
    let Some((config, secret)) = network_fixture(driver, env) else {
        return;
    };
    let mut core = Core::spawn();
    core.initialize();
    let connect = json!({
        "profileId": "network-cancel",
        "config": config,
        "secret": secret
    });
    let session = core.result("db/connect", connect.clone());
    let observer = core.result("db/connect", connect);
    let query = core.result(
        "db/execute",
        json!({"sessionId": session["sessionId"], "sql": sql}),
    );
    let query_id = query["queryId"].as_str().expect("query identifier");
    let observe = |core: &mut Core| {
        let execution = core.result(
            "db/execute",
            json!({"sessionId": observer["sessionId"], "sql": observer_sql}),
        );
        let outcome = core.outcome(execution["queryId"].as_str().expect("observer query"));
        let result_id = outcome["resultId"].as_str().expect("observer result");
        let page = core.result(
            "db/fetchRows",
            json!({"resultId": result_id, "offset": 0, "limit": 1}),
        );
        core.notify("db/disposeResult", json!({"resultId": result_id}));
        page["rows"][0][0].as_u64().expect("server activity count")
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    while observe(&mut core) == 0 {
        assert!(
            Instant::now() < deadline,
            "server did not start the sleep query"
        );
        thread::sleep(Duration::from_millis(10));
    }

    let started = Instant::now();
    core.result("db/cancel", json!({"queryId": query_id}));
    core.result("db/cancel", json!({"queryId": query_id}));
    let outcome = core.outcome(query_id);
    assert!(
        outcome["error"]["code"] == "CANCELLED"
            || (driver == "mysql" && outcome["kind"] == "finished"),
        "{outcome}"
    );
    assert_eq!(
        observe(&mut core),
        0,
        "the query is still active on the server"
    );
    assert!(started.elapsed() < Duration::from_secs(2));

    core.call("shutdown", Value::Null);
    core.notify("exit", Value::Null);
    let stderr = core.stderr.clone();
    let (code, log) = core.finish();
    assert_eq!(code, 0);
    assert!(
        !log.iter()
            .any(|line| line.to_string().contains(secret.as_str()))
    );
    assert!(
        !stderr.lock().expect("lock").contains(secret.as_str()),
        "secret leaked to stderr"
    );
}

#[cfg(feature = "sqlite")]
#[test]
fn guarded_sqlite_execution_and_manual_transactions() {
    let dir = tempfile::tempdir().expect("database dir");
    let mut core = Core::spawn();
    core.initialize();
    let path = dir.path().join("manual.db");
    let session = core.result(
        "db/connect",
        json!({
            "profileId": "manual",
            "config": {"driver": "sqlite", "path": path, "createIfMissing": true}
        }),
    )["sessionId"]
        .clone();
    fn execute(core: &mut Core, session: &Value, sql: &str) -> Value {
        let query = core.result("db/execute", json!({"sessionId": session, "sql": sql}));
        core.outcome(query["queryId"].as_str().expect("query id"))
    }
    assert_eq!(
        execute(&mut core, &session, "CREATE TABLE items (id INT)")["kind"],
        "finished"
    );
    // Submit BEGIN and EXECUTE without waiting for BEGIN's response.
    core.send(&json!({
        "jsonrpc": "2.0", "id": 1000, "method": "db/transaction",
        "params": {"sessionId": session, "action": "begin"}
    }));
    assert_eq!(
        execute(&mut core, &session, "INSERT INTO items VALUES (1)")["kind"],
        "finished"
    );
    assert!(core.wait(|response| response["id"] == 1000)["error"].is_null());
    core.result(
        "db/transaction",
        json!({"sessionId": session, "action":"rollback"}),
    );
    core.result(
        "db/transaction",
        json!({"sessionId": session, "action":"begin"}),
    );
    assert_eq!(
        execute(&mut core, &session, "INSERT INTO items VALUES (2)")["kind"],
        "finished"
    );
    core.result(
        "db/transaction",
        json!({"sessionId": session, "action":"commit"}),
    );
    assert_eq!(core.error_code("db/execute", json!({
        "sessionId": session, "sql": "SELECT 1; DELETE FROM items", "confirmDestructive": true
    })), "CONFIRMATION_REQUIRED");
    let safe = core.result(
        "db/execute",
        json!({
            "sessionId": session, "sql": "SELECT id FROM items; DELETE FROM items",
            "cursorOffset": 1, "confirmDestructive": true,
        }),
    );
    let done = core.outcome(safe["queryId"].as_str().expect("query id"));
    let rows = core.result(
        "db/fetchRows",
        json!({"resultId": done["resultId"], "offset": 0, "limit": 10}),
    );
    assert_eq!(rows["rows"], json!([[2]]));
    let reader = core.result(
        "db/connect",
        json!({
            "profileId": "read-only",
            "config": {"driver": "sqlite", "path": path, "readOnly": true}
        }),
    )["sessionId"]
        .clone();
    // Drive the real database without requesting classification.
    assert_eq!(
        execute(&mut core, &reader, "REPLACE INTO items VALUES (3)")["error"]["code"],
        "SQL_ERROR"
    );
    core.call("shutdown", Value::Null);
    core.notify("exit", Value::Null);
    assert_eq!(core.finish().0, 0);
}

#[cfg(feature = "sqlite")]
#[test]
fn sql_language_uses_bound_catalog_and_refreshes_during_queries() {
    let dir = tempfile::tempdir().expect("database dir");
    let mut core = Core::spawn();
    let init = core.initialize();
    assert_eq!(init["capabilities"]["textDocumentSync"], 1);
    let path = dir.path().join("completions.db");
    let session = core.result(
        "db/connect",
        json!({
            "profileId": "editor",
            "config": {"driver": "sqlite", "path": path, "createIfMissing": true}
        }),
    )["sessionId"]
        .clone();
    let ddl = core.result("db/execute", json!({"sessionId": session, "sql":
        "CREATE TABLE parent (id INT PRIMARY KEY); CREATE TABLE child (parent_id INT NOT NULL REFERENCES parent(id));"
    }));
    assert_eq!(
        core.outcome(ddl["queryId"].as_str().expect("query"))["kind"],
        "finished"
    );

    let uri = "file:///queries/catalog.sql";
    core.notify(
        "textDocument/didOpen",
        json!({"textDocument": {"uri": uri, "version": 1, "text": "SELECT * FROM "}}),
    );
    let warning = core.wait(|value| value["method"] == "textDocument/publishDiagnostics");
    assert_eq!(warning["params"]["diagnostics"][0]["severity"], 3);
    core.notify(
        "db/bindDocument",
        json!({"uri": uri, "binding": {"driver": "sqlite", "sessionId": session}}),
    );
    let request = |character: u32| json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": character}});
    fn labels(response: &Value) -> Vec<&str> {
        response
            .as_array()
            .expect("completion items")
            .iter()
            .filter_map(|item| item["label"].as_str())
            .collect()
    }
    let first = core.result("textDocument/completion", request(14));
    assert!(labels(&first).contains(&"child"), "{first}");

    let running = core.result("db/execute", json!({"sessionId": session, "sql":
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<1000000000) SELECT sum(x) FROM n"
    }));
    core.notify(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": uri, "version": 2},
            "contentChanges": [{"text": "SELECT c.parent_id FROM child AS c"}]
        }),
    );
    let columns = core.result("textDocument/completion", request(11));
    assert!(labels(&columns).contains(&"parent_id"), "{columns}");
    let start = Instant::now();
    let cached = core.result("textDocument/completion", request(11));
    assert_eq!(columns, cached);
    assert!(
        start.elapsed() < Duration::from_millis(100),
        "cached completion blocked behind a query"
    );
    let hover = core.result("textDocument/hover", request(14));
    let hover = hover["contents"]["value"].as_str().expect("hover detail");
    assert!(
        hover.contains("NOT NULL") && hover.contains("References parent(id)"),
        "{hover}"
    );
    core.result("db/cancel", json!({"queryId": running["queryId"]}));
    assert_eq!(
        core.outcome(running["queryId"].as_str().expect("query"))["error"]["code"],
        "CANCELLED"
    );

    let ddl = core.result(
        "db/execute",
        json!({"sessionId": session, "sql": "CREATE VIEW added_view AS SELECT 1"}),
    );
    assert_eq!(
        core.outcome(ddl["queryId"].as_str().expect("query"))["kind"],
        "finished"
    );
    core.notify(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": uri, "version": 3},
            "contentChanges": [{"text": "SELECT * FROM "}]
        }),
    );
    let stale = core.result("textDocument/completion", request(14));
    assert!(!labels(&stale).contains(&"added_view"));
    core.result("db/refreshSchema", json!({"sessionId": session}));
    let refreshed = core.result("textDocument/completion", request(14));
    assert!(labels(&refreshed).contains(&"added_view"), "{refreshed}");

    core.call("shutdown", Value::Null);
    core.notify("exit", Value::Null);
    assert_eq!(core.finish().0, 0);
}

#[test]
fn test_connection_checks_connectivity_without_opening_a_session() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("probe.db");
    let mut core = Core::spawn();
    core.initialize();

    let result = core.result(
        "db/testConnection",
        json!({
            "config": {
                "driver": "sqlite",
                "path": db_path,
                "createIfMissing": true
            },
            "secret": "sentinel-probe-secret"
        }),
    );
    assert!(
        result["serverVersion"]
            .as_str()
            .is_some_and(|v| v.contains("SQLite")),
        "{result}"
    );
    assert!(result["latencyMs"].is_u64(), "{result}");
    assert_eq!(result["tlsActive"], false);

    // Invalid params must not echo the secret back.
    let bad = core.call(
        "db/testConnection",
        json!({ "config": "bad", "secret": "sentinel-bad-secret" }),
    );
    assert_eq!(bad["error"]["data"]["code"], "INVALID_PARAMS");
    assert!(!bad.to_string().contains("sentinel-bad-secret"));

    core.call("shutdown", Value::Null);
    core.notify("exit", Value::Null);
    let stderr = core.stderr();
    assert_eq!(core.finish().0, 0);
    assert!(!stderr.contains("sentinel-probe-secret"));
    assert!(!stderr.contains("sentinel-bad-secret"));
}

#[test]
fn browse_table_builds_dialect_sql_and_streams_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("browse.db");
    let mut core = Core::spawn();
    core.initialize();
    let session = core.result(
        "db/connect",
        json!({
            "profileId": "p-browse",
            "config": { "driver": "sqlite", "path": db_path, "createIfMissing": true }
        }),
    )["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    let setup = core.result(
        "db/execute",
        json!({
            "sessionId": session,
            "sql": "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT); INSERT INTO items VALUES (1, 'alpha'), (2, 'beta'), (3, 'gamma');"
        }),
    );
    assert_eq!(
        core.outcome(setup["queryId"].as_str().expect("q"))["kind"],
        "finished"
    );

    let browse = core.result(
        "db/browseTable",
        json!({
            "sessionId": session,
            "path": ["main", "items"],
            "filters": [{ "column": "name", "operator": "neq", "value": "alpha" }],
            "sort": [{ "column": "id", "descending": true }],
            "limit": 10,
            "offset": 0
        }),
    );
    assert!(
        browse["sql"]
            .as_str()
            .is_some_and(|sql| sql.contains("ORDER BY \"id\" DESC LIMIT 10")),
        "{browse}"
    );
    let outcome = core.outcome(browse["queryId"].as_str().expect("queryId"));
    assert_eq!(outcome["kind"], "finished");
    assert_eq!(outcome["rowCount"], 2);
    let result_id = outcome["resultId"].as_str().expect("resultId");
    let page = core.result(
        "db/fetchRows",
        json!({ "resultId": result_id, "offset": 0, "limit": 10 }),
    );
    assert_eq!(page["rows"], json!([[3, "gamma"], [2, "beta"]]));

    core.call("shutdown", Value::Null);
    core.notify("exit", Value::Null);
    assert_eq!(core.finish().0, 0);
}

#[test]
fn inline_table_edits_enforce_pk_types_rollback_and_read_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("edits.db");
    let mut core = Core::spawn();
    core.initialize();

    let session = core.result(
        "db/connect",
        json!({
            "profileId": "p-edit",
            "config": { "driver": "sqlite", "path": db_path, "createIfMissing": true }
        }),
    )["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    let setup = core.result(
        "db/execute",
        json!({
            "sessionId": session,
            "sql": "CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance TEXT NOT NULL, note TEXT, code TEXT UNIQUE); \
                    CREATE TABLE no_pk (val TEXT); \
                    INSERT INTO accounts VALUES (9007199254740993, '100.5000', 'init', 'A1'), (2, '20.00', '', 'B2');"
        }),
    );
    assert_eq!(
        core.outcome(setup["queryId"].as_str().expect("q"))["kind"],
        "finished"
    );

    // Browse annotates PK columns on Columns event.
    let browse = core.result(
        "db/browseTable",
        json!({ "sessionId": session, "path": ["main", "accounts"], "limit": 10 }),
    );
    let browse_qid = browse["queryId"].as_str().expect("q").to_owned();
    assert_eq!(core.outcome(&browse_qid)["kind"], "finished");
    let col_event = core
        .pending
        .iter()
        .find(|m| m["params"]["queryId"] == browse_qid && m["params"]["kind"] == "columns")
        .expect("columns event");
    assert_eq!(col_event["params"]["columns"][0]["isPrimaryKey"], true);
    assert_eq!(col_event["params"]["columns"][1]["isPrimaryKey"], false);

    // PK-less table is cleanly rejected.
    assert_eq!(
        core.error_code(
            "db/planTableEdits",
            json!({
                "sessionId": session,
                "path": ["main", "no_pk"],
                "edits": [{ "kind": "insert", "values": [{ "column": "val", "value": { "kind": "text", "value": "x" } }] }]
            })
        ),
        "INVALID_PARAMS"
    );

    // Plan and apply UPDATE + INSERT + DELETE preserving bigint > 2^53, exact decimal, and NULL vs "".
    let edits = json!([
        {
            "kind": "update",
            "primaryKey": [{ "column": "id", "value": { "kind": "int", "value": "9007199254740993" } }],
            "changes": [
                { "column": "balance", "value": { "kind": "decimal", "value": "99999999999.123456" } },
                { "column": "note", "value": { "kind": "null" } }
            ]
        },
        {
            "kind": "insert",
            "values": [
                { "column": "id", "value": { "kind": "int", "value": "9007199254740994" } },
                { "column": "balance", "value": { "kind": "decimal", "value": "0.01" } },
                { "column": "note", "value": { "kind": "text", "value": "" } },
                { "column": "code", "value": { "kind": "text", "value": "C3" } }
            ]
        },
        {
            "kind": "delete",
            "primaryKey": [{ "column": "id", "value": { "kind": "int", "value": "2" } }]
        }
    ]);
    let plan = core.result(
        "db/planTableEdits",
        json!({ "sessionId": session, "path": ["main", "accounts"], "edits": edits }),
    );
    assert_eq!(plan["destructive"], true);
    assert_eq!(
        plan["summary"],
        json!({ "inserts": 1, "updates": 1, "deletes": 1 })
    );

    // Destructive confirmation gate fires when requested.
    assert_eq!(
        core.error_code(
            "db/applyTableEdits",
            json!({
                "sessionId": session,
                "path": ["main", "accounts"],
                "edits": edits,
                "confirmDestructive": true
            })
        ),
        "CONFIRMATION_REQUIRED"
    );

    let applied = core.result(
        "db/applyTableEdits",
        json!({
            "sessionId": session,
            "path": ["main", "accounts"],
            "edits": edits,
            "confirmDestructive": true,
            "confirmed": true
        }),
    );
    assert_eq!(applied["inserted"], 1);
    assert_eq!(applied["updated"], 1);
    assert_eq!(applied["deleted"], 1);

    // Constraint violation in second statement rolls back first statement completely.
    let failing_batch = json!([
        {
            "kind": "update",
            "primaryKey": [{ "column": "id", "value": { "kind": "int", "value": "9007199254740993" } }],
            "changes": [{ "column": "balance", "value": { "kind": "decimal", "value": "0.00" } }]
        },
        {
            "kind": "insert",
            "values": [
                { "column": "id", "value": { "kind": "int", "value": "99" } },
                { "column": "balance", "value": { "kind": "decimal", "value": "1.00" } },
                { "column": "code", "value": { "kind": "text", "value": "A1" } }
            ]
        }
    ]);
    assert_eq!(
        core.error_code(
            "db/applyTableEdits",
            json!({ "sessionId": session, "path": ["main", "accounts"], "edits": failing_batch })
        ),
        "SQL_ERROR"
    );

    // Verify rollback preserved exact decimal, bigint > 2^53, NULL, and empty string.
    let check = core.result(
        "db/execute",
        json!({ "sessionId": session, "sql": "SELECT id, balance, note, code FROM accounts ORDER BY id" }),
    );
    let check_out = core.outcome(check["queryId"].as_str().expect("q"));
    let page = core.result(
        "db/fetchRows",
        json!({ "resultId": check_out["resultId"], "offset": 0, "limit": 10 }),
    );
    assert_eq!(
        page["rows"],
        json!([
            ["9007199254740993", "99999999999.123456", null, "A1"],
            ["9007199254740994", "0.01", "", "C3"]
        ])
    );

    // Read-only profile rejects inline edits at the database level.
    let ro_session = core.result(
        "db/connect",
        json!({
            "profileId": "p-edit-ro",
            "config": { "driver": "sqlite", "path": db_path, "readOnly": true }
        }),
    )["sessionId"]
        .as_str()
        .expect("ro session")
        .to_owned();
    assert_eq!(
        core.error_code(
            "db/applyTableEdits",
            json!({
                "sessionId": ro_session,
                "path": ["main", "accounts"],
                "edits": [{
                    "kind": "update",
                    "primaryKey": [{ "column": "id", "value": { "kind": "int", "value": "9007199254740993" } }],
                    "changes": [{ "column": "note", "value": { "kind": "text", "value": "blocked" } }]
                }]
            })
        ),
        "SQL_ERROR"
    );

    core.call("shutdown", Value::Null);
    core.notify("exit", Value::Null);
    assert_eq!(core.finish().0, 0);
}

#[test]
fn describe_table_and_plan_ddl_round_trip_create_alter_drop() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("ddl.db");
    let mut core = Core::spawn();
    core.initialize();

    let session = core.result(
        "db/connect",
        json!({
            "profileId": "p-ddl",
            "config": { "driver": "sqlite", "path": db_path, "createIfMissing": true }
        }),
    )["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    // Plan and run CREATE TABLE.
    let create_plan = core.result(
        "db/planTableDdl",
        json!({
            "sessionId": session,
            "operation": {
                "kind": "createTable",
                "name": "widgets",
                "columns": [
                    { "name": "id", "dataType": "INTEGER", "nullable": false, "primaryKey": true, "autoIncrement": true },
                    { "name": "title", "dataType": "TEXT", "nullable": false }
                ],
                "primaryKey": ["id"],
                "indexes": [{ "name": "idx_widgets_title", "columns": ["title"], "unique": true }],
                "foreignKeys": []
            }
        }),
    );
    assert_eq!(create_plan["destructive"], false);
    let create_sql = create_plan["statements"]
        .as_array()
        .expect("statements")
        .iter()
        .map(|v| v.as_str().expect("str"))
        .collect::<Vec<_>>()
        .join("\n");
    let run_create = core.result(
        "db/execute",
        json!({ "sessionId": session, "sql": create_sql }),
    );
    assert_eq!(
        core.outcome(run_create["queryId"].as_str().expect("q"))["kind"],
        "finished"
    );

    // Describe the created table on the metadata connection.
    let desc = core.result(
        "db/describeTable",
        json!({ "sessionId": session, "path": ["main", "widgets"] }),
    );
    assert_eq!(desc["table"], "widgets");
    assert_eq!(desc["primaryKey"], json!(["id"]));
    assert_eq!(desc["columns"].as_array().expect("cols").len(), 2);
    assert!(
        desc["ddl"]
            .as_str()
            .is_some_and(|s| s.contains("CREATE TABLE"))
    );

    // Plan and run ALTER TABLE (add column).
    let alter_plan = core.result(
        "db/planTableDdl",
        json!({
            "sessionId": session,
            "operation": {
                "kind": "alterTable",
                "path": ["main", "widgets"],
                "changes": [
                    { "kind": "addColumn", "column": { "name": "sku", "dataType": "TEXT", "nullable": true } }
                ]
            }
        }),
    );
    let alter_sql = alter_plan["statements"][0].as_str().expect("alter sql");
    let run_alter = core.result(
        "db/execute",
        json!({ "sessionId": session, "sql": alter_sql }),
    );
    assert_eq!(
        core.outcome(run_alter["queryId"].as_str().expect("q"))["kind"],
        "finished"
    );

    let desc_after = core.result(
        "db/describeTable",
        json!({ "sessionId": session, "path": ["main", "widgets"] }),
    );
    assert_eq!(desc_after["columns"].as_array().expect("cols").len(), 3);

    // Plan and run DROP TABLE.
    let drop_plan = core.result(
        "db/planTableDdl",
        json!({
            "sessionId": session,
            "operation": { "kind": "dropTable", "path": ["main", "widgets"], "ifExists": true }
        }),
    );
    assert_eq!(drop_plan["destructive"], true);
    let drop_sql = drop_plan["statements"][0].as_str().expect("drop sql");
    let run_drop = core.result(
        "db/execute",
        json!({ "sessionId": session, "sql": drop_sql }),
    );
    assert_eq!(
        core.outcome(run_drop["queryId"].as_str().expect("q"))["kind"],
        "finished"
    );

    core.call("shutdown", Value::Null);
    core.notify("exit", Value::Null);
    assert_eq!(core.finish().0, 0);
}

#[cfg(feature = "sqlite")]
#[test]
fn export_import_and_sqlite_backup_jobs_work_end_to_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("ops.db");
    let mut core = Core::spawn();
    core.initialize();

    let session = core.result(
        "db/connect",
        json!({
            "profileId": "p-ops",
            "config": { "driver": "sqlite", "path": db_path, "createIfMissing": true }
        }),
    )["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    let setup = core.result(
        "db/execute",
        json!({
            "sessionId": session,
            "sql": "PRAGMA journal_mode = WAL; CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL, score INTEGER, code TEXT UNIQUE);"
        }),
    );
    assert_eq!(
        core.outcome(setup["queryId"].as_str().expect("q"))["kind"],
        "finished"
    );

    // 1. Preview & import CSV into people.
    let csv_path = dir.path().join("people.csv");
    std::fs::write(&csv_path, "id;name;score;code\n1;Ada;100;C1\n2;Grace;;C2\n")
        .expect("write csv");

    let preview = core.result(
        "db/previewImport",
        json!({
            "sourcePath": csv_path,
            "format": "csv",
            "delimiter": ";",
            "hasHeader": true,
            "maxRows": 10
        }),
    );
    assert_eq!(preview["headers"], json!(["id", "name", "score", "code"]));
    assert_eq!(preview["rows"].as_array().expect("rows").len(), 2);

    let import_start = core.result(
        "db/importData",
        json!({
            "sessionId": session,
            "profileId": "p-ops",
            "path": ["main", "people"],
            "format": "csv",
            "sourcePath": csv_path,
            "mapping": [
                { "sourceColumn": "id", "targetColumn": "id" },
                { "sourceColumn": "name", "targetColumn": "name" },
                { "sourceColumn": "score", "targetColumn": "score" },
                { "sourceColumn": "code", "targetColumn": "code" }
            ],
            "options": { "delimiter": ";", "hasHeader": true, "batchSize": 10 }
        }),
    );
    let import_job_id = import_start["jobId"].as_str().expect("jobId").to_owned();
    let import_done = core.wait(|m| {
        m["method"] == "db/jobEvent"
            && m["params"]["jobId"] == import_job_id
            && matches!(
                m["params"]["kind"].as_str(),
                Some("finished" | "failed" | "cancelled")
            )
    });
    assert_eq!(import_done["params"]["kind"], "finished", "{import_done}");
    assert_eq!(import_done["params"]["rowsProcessed"], 2);

    // 2. Failing JSON import rolls back the batch and reports the row range.
    let bad_json_path = dir.path().join("bad.json");
    std::fs::write(
        &bad_json_path,
        r#"[{"id": 3, "name": "Linus", "score": 50, "code": "C3"}, {"id": 4, "name": "Dup", "score": 10, "code": "C1"}]"#,
    )
    .expect("write bad json");
    let bad_start = core.result(
        "db/importData",
        json!({
            "sessionId": session,
            "profileId": "p-ops",
            "path": ["main", "people"],
            "format": "json",
            "sourcePath": bad_json_path,
            "mapping": [
                { "sourceColumn": "id", "targetColumn": "id" },
                { "sourceColumn": "name", "targetColumn": "name" },
                { "sourceColumn": "score", "targetColumn": "score" },
                { "sourceColumn": "code", "targetColumn": "code" }
            ],
            "options": { "batchSize": 10 }
        }),
    );
    let bad_job_id = bad_start["jobId"].as_str().expect("jobId").to_owned();
    let bad_done = core.wait(|m| {
        m["method"] == "db/jobEvent"
            && m["params"]["jobId"] == bad_job_id
            && matches!(
                m["params"]["kind"].as_str(),
                Some("finished" | "failed" | "cancelled")
            )
    });
    assert_eq!(bad_done["params"]["kind"], "failed", "{bad_done}");
    assert!(
        bad_done["params"]["error"]["message"]
            .as_str()
            .is_some_and(|s| s.contains("rows 1..=2")),
        "{bad_done}"
    );

    // 3. Query imported rows and export with NDJSON and batched SQL options.
    let sel = core.result(
        "db/execute",
        json!({ "sessionId": session, "sql": "SELECT id, name, score, code FROM people ORDER BY id" }),
    );
    let sel_out = core.outcome(sel["queryId"].as_str().expect("q"));
    let result_id = sel_out["resultId"].as_str().expect("resultId");
    let page = core.result(
        "db/fetchRows",
        json!({ "resultId": result_id, "offset": 0, "limit": 10 }),
    );
    // Row 3 from the rolled-back batch must NOT exist!
    assert_eq!(
        page["rows"],
        json!([[1, "Ada", 100, "C1"], [2, "Grace", null, "C2"]])
    );

    let ndjson_out = dir.path().join("people.ndjson");
    let exp = core.result(
        "db/export",
        json!({
            "resultId": result_id,
            "format": "json",
            "targetPath": ndjson_out,
            "options": { "jsonNdjson": true }
        }),
    );
    assert_eq!(exp["rowsWritten"], 2);
    let ndjson_text = std::fs::read_to_string(&ndjson_out).expect("read ndjson");
    assert_eq!(ndjson_text.lines().count(), 2);

    // 4. Online SQLite backup + reopen integrity_check + no-overwrite guard.
    let backup_path = dir.path().join("ops-backup.db");
    let bak_start = core.result(
        "db/startBackup",
        json!({
            "profileId": "p-ops",
            "config": { "driver": "sqlite", "path": db_path },
            "targetPath": backup_path
        }),
    );
    let bak_job_id = bak_start["jobId"].as_str().expect("jobId").to_owned();
    let bak_done = core.wait(|m| {
        m["method"] == "db/jobEvent"
            && m["params"]["jobId"] == bak_job_id
            && matches!(
                m["params"]["kind"].as_str(),
                Some("finished" | "failed" | "cancelled")
            )
    });
    assert_eq!(bak_done["params"]["kind"], "finished", "{bak_done}");
    assert!(backup_path.exists());

    // Reopen the backup database and verify integrity + rows.
    let bak_session = core.result(
        "db/connect",
        json!({
            "profileId": "p-ops-bak",
            "config": { "driver": "sqlite", "path": backup_path, "readOnly": true }
        }),
    )["sessionId"]
        .as_str()
        .expect("bak session")
        .to_owned();
    let check_q = core.result(
        "db/execute",
        json!({ "sessionId": bak_session, "sql": "PRAGMA integrity_check" }),
    );
    let check_out = core.outcome(check_q["queryId"].as_str().expect("q"));
    let check_rows = core.result(
        "db/fetchRows",
        json!({ "resultId": check_out["resultId"], "offset": 0, "limit": 10 }),
    );
    assert_eq!(check_rows["rows"], json!([["ok"]]));

    // Second backup to the exact same path must fail without overwriting.
    let dup_start = core.result(
        "db/startBackup",
        json!({
            "profileId": "p-ops",
            "config": { "driver": "sqlite", "path": db_path },
            "targetPath": backup_path
        }),
    );
    let dup_job_id = dup_start["jobId"].as_str().expect("jobId").to_owned();
    let dup_done = core.wait(|m| {
        m["method"] == "db/jobEvent"
            && m["params"]["jobId"] == dup_job_id
            && matches!(
                m["params"]["kind"].as_str(),
                Some("finished" | "failed" | "cancelled")
            )
    });
    assert_eq!(dup_done["params"]["kind"], "failed", "{dup_done}");

    // db/cancelJob is idempotent on completed/unknown jobs.
    core.result("db/cancelJob", json!({ "jobId": bak_job_id }));

    // db/startRestore enforces explicit confirmation.
    assert_eq!(
        core.error_code(
            "db/startRestore",
            json!({
                "profileId": "p-pg",
                "config": { "driver": "postgres", "host": "127.0.0.1", "port": 5432, "database": "app", "user": "app" },
                "sourcePath": backup_path,
                "confirmed": false
            })
        ),
        "CONFIRMATION_REQUIRED"
    );

    core.call("shutdown", Value::Null);
    core.notify("exit", Value::Null);
    assert_eq!(core.finish().0, 0);
}

/// Runs SQL on a session, asserts success, and returns the first page of rows.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn query_rows(core: &mut Core, session: &str, sql: &str) -> Value {
    let execution = core.result("db/execute", json!({"sessionId": session, "sql": sql}));
    let outcome = core.outcome(execution["queryId"].as_str().expect("query ID"));
    assert_eq!(outcome["kind"], "finished", "{sql}: {outcome}");
    let Some(result_id) = outcome["resultId"].as_str() else {
        return Value::Null;
    };
    let page = core.result(
        "db/fetchRows",
        json!({"resultId": result_id, "offset": 0, "limit": 100}),
    );
    core.notify("db/disposeResult", json!({"resultId": result_id}));
    page["rows"].clone()
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
fn wait_job(core: &mut Core, job_id: &str) -> Value {
    let job_id = job_id.to_owned();
    core.wait(move |m| {
        m["method"] == "db/jobEvent"
            && m["params"]["jobId"] == job_id.as_str()
            && matches!(
                m["params"]["kind"].as_str(),
                Some("finished" | "failed" | "cancelled")
            )
    })["params"]
        .clone()
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
fn planned_sql(plan: &Value) -> String {
    plan["statements"]
        .as_array()
        .expect("planned statements")
        .iter()
        .map(|s| s.as_str().expect("statement text"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Phase 3 workspace operations against a live server: PK-keyed inline DML
/// with exact types and full rollback, stale-row detection, read-only
/// enforcement, `describeTable`, visual DDL round trips, and streaming import.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn network_table_workspace(driver: &str, env: &str) {
    let Some((config, secret)) = network_fixture(driver, env) else {
        return;
    };
    let postgres = driver == "postgres";
    let database = config["database"].as_str().expect("database").to_owned();
    let path = |table: &str| -> Value {
        if postgres {
            json!([database, "public", table])
        } else {
            json!([database, table])
        }
    };
    let mut core = Core::spawn();
    core.initialize();
    let session = core.result(
        "db/connect",
        json!({"profileId": "p3-network", "config": config, "secret": secret}),
    )["sessionId"]
        .as_str()
        .expect("session")
        .to_owned();

    let (amount, json_type, bool_type, bytes_type) = if postgres {
        ("numeric(30,6)", "jsonb", "boolean", "bytea")
    } else {
        ("DECIMAL(30,6)", "JSON", "BOOLEAN", "BLOB")
    };
    for statement in [
        "DROP TABLE IF EXISTS quarry_p3_ledger".to_owned(),
        "DROP TABLE IF EXISTS quarry_p3_accounts".to_owned(),
        "DROP TABLE IF EXISTS quarry_p3_nopk".to_owned(),
        "DROP TABLE IF EXISTS quarry_p3_import".to_owned(),
        format!(
            "CREATE TABLE quarry_p3_accounts (id BIGINT PRIMARY KEY, balance {amount} NOT NULL, \
             note TEXT, active {bool_type}, payload {json_type}, bin {bytes_type}, code VARCHAR(10) UNIQUE)"
        ),
        "CREATE TABLE quarry_p3_nopk (val TEXT)".to_owned(),
        "INSERT INTO quarry_p3_accounts (id, balance, note, active, code) VALUES \
         (9007199254740993, 100.5, 'init', TRUE, 'A1'), (2, 20, '', FALSE, 'B2')"
            .to_owned(),
    ] {
        query_rows(&mut core, &session, &statement);
    }

    // Browsing annotates primary-key columns for the grid.
    let browse = core.result(
        "db/browseTable",
        json!({"sessionId": session, "path": path("quarry_p3_accounts"), "limit": 10}),
    );
    let browse_id = browse["queryId"].as_str().expect("browse").to_owned();
    assert_eq!(core.outcome(&browse_id)["kind"], "finished");
    let columns = core
        .pending
        .iter()
        .find(|m| m["params"]["queryId"] == browse_id && m["params"]["kind"] == "columns")
        .expect("columns event")["params"]["columns"]
        .clone();
    assert_eq!(columns[0]["isPrimaryKey"], true, "{columns}");
    assert_eq!(columns[1]["isPrimaryKey"], false, "{columns}");

    assert_eq!(
        core.error_code(
            "db/planTableEdits",
            json!({"sessionId": session, "path": path("quarry_p3_nopk"), "edits": [
                {"kind": "insert", "values": [{"column": "val", "value": {"kind": "text", "value": "x"}}]}
            ]})
        ),
        "INVALID_PARAMS"
    );

    let big = json!({"column": "id", "value": {"kind": "int", "value": "9007199254740993"}});
    let edits = json!([
        {"kind": "update", "primaryKey": [big], "changes": [
            {"column": "balance", "value": {"kind": "decimal", "value": "99999999999.123456"}},
            {"column": "note", "value": {"kind": "null"}},
            {"column": "active", "value": {"kind": "bool", "value": false}},
            {"column": "payload", "value": {"kind": "json", "value": "{\"k\": [1, 2]}"}},
            {"column": "bin", "value": {"kind": "bytesHex", "value": "00ff10"}}
        ]},
        {"kind": "insert", "values": [
            {"column": "id", "value": {"kind": "int", "value": "9007199254740994"}},
            {"column": "balance", "value": {"kind": "decimal", "value": "0.000001"}},
            {"column": "note", "value": {"kind": "text", "value": ""}},
            {"column": "code", "value": {"kind": "text", "value": "C3"}}
        ]},
        {"kind": "delete", "primaryKey": [{"column": "id", "value": {"kind": "int", "value": "2"}}]}
    ]);
    let plan = core.result(
        "db/planTableEdits",
        json!({"sessionId": session, "path": path("quarry_p3_accounts"), "edits": edits}),
    );
    assert_eq!(plan["destructive"], true);
    assert_eq!(
        core.error_code(
            "db/applyTableEdits",
            json!({"sessionId": session, "path": path("quarry_p3_accounts"), "edits": edits,
                   "confirmDestructive": true})
        ),
        "CONFIRMATION_REQUIRED"
    );
    let applied = core.result(
        "db/applyTableEdits",
        json!({"sessionId": session, "path": path("quarry_p3_accounts"), "edits": edits,
               "confirmDestructive": true, "confirmed": true}),
    );
    assert_eq!(
        (
            &applied["inserted"],
            &applied["updated"],
            &applied["deleted"]
        ),
        (&json!(1), &json!(1), &json!(1))
    );

    // Re-saving an unchanged value still matches exactly one row; MySQL
    // reports zero changed rows here, which must not count as a stale row.
    let unchanged = json!([{"kind": "update", "primaryKey": [big], "changes": [
        {"column": "code", "value": {"kind": "text", "value": "A1"}}
    ]}]);
    core.result(
        "db/applyTableEdits",
        json!({"sessionId": session, "path": path("quarry_p3_accounts"), "edits": unchanged}),
    );

    // An edit whose row disappeared (deleted elsewhere) must fail and roll
    // back the whole batch instead of silently reporting success.
    let stale = json!([
        {"kind": "update", "primaryKey": [big], "changes": [
            {"column": "note", "value": {"kind": "text", "value": "lost"}}
        ]},
        {"kind": "update", "primaryKey": [{"column": "id", "value": {"kind": "int", "value": "2"}}],
         "changes": [{"column": "note", "value": {"kind": "text", "value": "gone"}}]}
    ]);
    let response = core.call(
        "db/applyTableEdits",
        json!({"sessionId": session, "path": path("quarry_p3_accounts"), "edits": stale}),
    );
    assert_eq!(response["error"]["data"]["code"], "SQL_ERROR", "{response}");
    assert!(
        response["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("matched 0 rows")),
        "{response}"
    );

    // A constraint violation in the second statement rolls back the first.
    let failing = json!([
        {"kind": "update", "primaryKey": [big], "changes": [
            {"column": "balance", "value": {"kind": "decimal", "value": "0"}}
        ]},
        {"kind": "insert", "values": [
            {"column": "id", "value": {"kind": "int", "value": "99"}},
            {"column": "balance", "value": {"kind": "decimal", "value": "1"}},
            {"column": "code", "value": {"kind": "text", "value": "A1"}}
        ]}
    ]);
    assert_eq!(
        core.error_code(
            "db/applyTableEdits",
            json!({"sessionId": session, "path": path("quarry_p3_accounts"), "edits": failing})
        ),
        "SQL_ERROR"
    );
    let id_text = if postgres {
        "CAST(id AS TEXT)"
    } else {
        "CAST(id AS CHAR)"
    };
    let cast = if postgres {
        "CAST(balance AS TEXT), note, CAST(active AS INT), encode(bin, 'hex'), code"
    } else {
        "CAST(balance AS CHAR), note, CAST(active AS SIGNED), HEX(bin), code"
    };
    let rows = query_rows(
        &mut core,
        &session,
        &format!("SELECT {id_text}, {cast} FROM quarry_p3_accounts ORDER BY id"),
    );
    let hex = if postgres { "00ff10" } else { "00FF10" };
    assert_eq!(
        rows,
        json!([
            ["9007199254740993", "99999999999.123456", null, 0, hex, "A1"],
            ["9007199254740994", "0.000001", "", null, null, "C3"]
        ])
    );
    let payload = query_rows(
        &mut core,
        &session,
        "SELECT payload FROM quarry_p3_accounts WHERE code = 'A1'",
    );
    let payload: Value =
        serde_json::from_str(payload[0][0].as_str().expect("JSON text")).expect("JSON payload");
    assert_eq!(payload, json!({"k": [1, 2]}));

    // Read-only profiles are rejected by the database itself.
    let mut read_only = config.clone();
    read_only["readOnly"] = json!(true);
    let ro_session = core.result(
        "db/connect",
        json!({"profileId": "p3-network-ro", "config": read_only, "secret": secret}),
    )["sessionId"]
        .clone();
    assert_eq!(
        core.error_code(
            "db/applyTableEdits",
            json!({"sessionId": ro_session, "path": path("quarry_p3_accounts"), "edits": unchanged})
        ),
        "SQL_ERROR"
    );

    // Visual Create / Describe / Alter / Drop round trip with a foreign key.
    let create = core.result(
        "db/planTableDdl",
        json!({"sessionId": session, "operation": {
            "kind": "createTable",
            "schema": if postgres { json!("public") } else { Value::Null },
            "name": "quarry_p3_ledger",
            "columns": [
                {"name": "id", "dataType": "BIGINT", "nullable": false, "primaryKey": true, "autoIncrement": true},
                {"name": "account_id", "dataType": "BIGINT", "nullable": false},
                {"name": "memo", "dataType": "VARCHAR(40)", "nullable": true, "defaultValue": "'none'"}
            ],
            "primaryKey": ["id"],
            "indexes": [{"name": "quarry_p3_ledger_memo", "columns": ["memo"], "unique": false}],
            "foreignKeys": [{"name": "quarry_p3_ledger_account", "columns": ["account_id"],
                "referencedTable": "quarry_p3_accounts", "referencedColumns": ["id"],
                "onDelete": "CASCADE"}]
        }}),
    );
    assert_eq!(create["destructive"], false);
    query_rows(&mut core, &session, &planned_sql(&create));
    let described = core.result(
        "db/describeTable",
        json!({"sessionId": session, "path": path("quarry_p3_ledger")}),
    );
    assert_eq!(described["primaryKey"], json!(["id"]), "{described}");
    assert_eq!(described["columns"].as_array().expect("columns").len(), 3);
    assert!(
        described["columns"][0]["isAutoIncrement"] == true,
        "{described}"
    );
    assert_eq!(
        described["foreignKeys"][0]["referencedColumns"],
        json!(["id"]),
        "{described}"
    );
    assert!(
        described["indexes"]
            .as_array()
            .expect("indexes")
            .iter()
            .any(|i| i["name"] == "quarry_p3_ledger_memo"),
        "{described}"
    );
    assert!(
        described["ddl"]
            .as_str()
            .is_some_and(|d| d.contains("CREATE TABLE")),
        "{described}"
    );
    query_rows(
        &mut core,
        &session,
        "INSERT INTO quarry_p3_ledger (account_id) VALUES (9007199254740993)",
    );

    let alter = core.result(
        "db/planTableDdl",
        json!({"sessionId": session, "operation": {
            "kind": "alterTable", "path": path("quarry_p3_ledger"),
            "changes": [
                {"kind": "addColumn", "column": {"name": "posted", "dataType": "INT", "nullable": true}},
                {"kind": "dropColumn", "name": "memo"}
            ]
        }}),
    );
    assert_eq!(alter["destructive"], true, "{alter}");
    query_rows(&mut core, &session, &planned_sql(&alter));
    let altered = core.result(
        "db/describeTable",
        json!({"sessionId": session, "path": path("quarry_p3_ledger")}),
    );
    let names: Vec<&str> = altered["columns"]
        .as_array()
        .expect("columns")
        .iter()
        .map(|c| c["name"].as_str().expect("name"))
        .collect();
    assert_eq!(names, ["id", "account_id", "posted"]);

    let drop = core.result(
        "db/planTableDdl",
        json!({"sessionId": session, "operation": {
            "kind": "dropTable", "path": path("quarry_p3_ledger"), "ifExists": false
        }}),
    );
    assert_eq!(drop["destructive"], true);
    query_rows(&mut core, &session, &planned_sql(&drop));
    let missing = core.call(
        "db/describeTable",
        json!({"sessionId": session, "path": path("quarry_p3_ledger")}),
    );
    assert_eq!(missing["error"]["data"]["code"], "SQL_ERROR", "{missing}");

    // CSV / JSON streaming import with exact values and batch rollback.
    query_rows(
        &mut core,
        &session,
        &format!(
            "CREATE TABLE quarry_p3_import (id BIGINT PRIMARY KEY, amount {amount}, \
             label VARCHAR(20) UNIQUE, flag {bool_type})"
        ),
    );
    let dir = tempfile::tempdir().expect("import dir");
    let csv = dir.path().join("rows.csv");
    std::fs::write(
        &csv,
        "id,amount,label,flag\n9007199254740995,12345678901234.000001,a,true\n2,,b,0\n",
    )
    .expect("write CSV");
    let mapping = json!([
        {"sourceColumn": "id", "targetColumn": "id"},
        {"sourceColumn": "amount", "targetColumn": "amount"},
        {"sourceColumn": "label", "targetColumn": "label"},
        {"sourceColumn": "flag", "targetColumn": "flag"}
    ]);
    let job = core.result(
        "db/importData",
        json!({"sessionId": session, "profileId": "p3-network", "path": path("quarry_p3_import"),
               "format": "csv", "sourcePath": csv, "mapping": mapping, "options": {"batchSize": 1}}),
    );
    let done = wait_job(&mut core, job["jobId"].as_str().expect("job"));
    assert_eq!(done["kind"], "finished", "{done}");
    assert_eq!(done["rowsProcessed"], 2);
    let exact = dir.path().join("exact.json");
    std::fs::write(
        &exact,
        "[{\"id\": 5, \"amount\": 98765432109876.543211, \"label\": \"e\", \"flag\": null}]",
    )
    .expect("write JSON");
    let job = core.result(
        "db/importData",
        json!({"sessionId": session, "profileId": "p3-network", "path": path("quarry_p3_import"),
               "format": "json", "sourcePath": exact, "mapping": mapping}),
    );
    let done = wait_job(&mut core, job["jobId"].as_str().expect("job"));
    assert_eq!(done["kind"], "finished", "{done}");
    let ndjson = dir.path().join("rows.ndjson");
    std::fs::write(
        &ndjson,
        "{\"id\": 3, \"amount\": 98765432109876.543211, \"label\": \"c\", \"flag\": false}\n\
         {\"id\": 4, \"amount\": 2, \"label\": \"a\", \"flag\": true}\n",
    )
    .expect("write NDJSON");
    let job = core.result(
        "db/importData",
        json!({"sessionId": session, "profileId": "p3-network", "path": path("quarry_p3_import"),
               "format": "json", "sourcePath": ndjson, "mapping": mapping}),
    );
    let failed = wait_job(&mut core, job["jobId"].as_str().expect("job"));
    assert_eq!(failed["kind"], "failed", "{failed}");
    let amount_text = if postgres {
        "CAST(amount AS TEXT)"
    } else {
        "CAST(amount AS CHAR)"
    };
    let imported = query_rows(
        &mut core,
        &session,
        &format!("SELECT {id_text}, {amount_text}, label FROM quarry_p3_import ORDER BY id"),
    );
    assert_eq!(
        imported,
        json!([
            ["2", null, "b"],
            ["5", "98765432109876.543211", "e"],
            ["9007199254740995", "12345678901234.000001", "a"]
        ])
    );

    for table in ["quarry_p3_import", "quarry_p3_accounts", "quarry_p3_nopk"] {
        query_rows(&mut core, &session, &format!("DROP TABLE {table}"));
    }
    core.call("shutdown", Value::Null);
    core.notify("exit", Value::Null);
    let stderr = core.stderr();
    assert_eq!(core.finish().0, 0);
    assert!(!stderr.contains(secret.as_str()), "secret leaked to stderr");
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_table_workspace_round_trips() {
    network_table_workspace("postgres", "QUARRY_TEST_POSTGRES_URL");
}

#[cfg(feature = "mysql")]
#[test]
fn mysql_table_workspace_round_trips() {
    network_table_workspace("mysql", "QUARRY_TEST_MYSQL_URL");
}

/// Whether `pg_dump` and `pg_restore` are on PATH. Required when CI asks for
/// live databases so a missing toolchain cannot silently skip the round trip.
#[cfg(feature = "postgres")]
fn pg_tools_available() -> bool {
    let found = ["pg_dump", "pg_restore"].iter().all(|tool| {
        Command::new(tool)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    });
    assert!(
        found || std::env::var_os("QUARRY_REQUIRE_PG_TOOLS").is_none(),
        "pg_dump and pg_restore must be installed"
    );
    found
}

/// Dumps a fixture schema with `db/startBackup`, restores it into a fresh
/// database with `db/startRestore`, and checks schema, rows, constraints,
/// sequence state, and binary data survive. Also checks destination
/// collisions, all-or-nothing restore failure, and read-only refusal.
#[cfg(feature = "postgres")]
fn with_route(mut params: Value, route: &Value) -> Value {
    if let (Some(params), Some(route)) = (params.as_object_mut(), route.as_object()) {
        params.extend(route.clone());
    }
    params
}

/// `route` holds extra request fields such as `ssh`, `sshSecret`, and
/// `approvedSshFingerprint`, merged into every connect, backup, and restore.
#[cfg(feature = "postgres")]
fn postgres_backup_restore(core: &mut Core, config: &Value, secret: &str, route: &Value) {
    let restored_db = format!("quarry_restore_{}", std::process::id());
    let session = core.result(
        "db/connect",
        with_route(
            json!({"profileId": "pg-backup", "config": config, "secret": secret}),
            route,
        ),
    )["sessionId"]
        .as_str()
        .expect("session")
        .to_owned();
    query_rows(
        core,
        &session,
        &format!(
            "DROP DATABASE IF EXISTS {restored_db}; DROP SCHEMA IF EXISTS quarry_backup CASCADE;
             CREATE SCHEMA quarry_backup;
             CREATE TABLE quarry_backup.owners (id serial PRIMARY KEY, email text UNIQUE NOT NULL,
                 credit numeric(20,4) CHECK (credit >= 0));
             CREATE TABLE quarry_backup.files (id bigint PRIMARY KEY,
                 owner_id int NOT NULL REFERENCES quarry_backup.owners(id), body bytea);
             INSERT INTO quarry_backup.owners (email, credit) VALUES ('a@example.test', 12.5),
                 ('b@example.test', 99999999.9999), ('c@example.test', 0);
             DELETE FROM quarry_backup.owners WHERE email = 'c@example.test';
             INSERT INTO quarry_backup.files VALUES (9007199254740993, 1, '\\x00ff7f80');
             CREATE DATABASE {restored_db}"
        ),
    );
    let dir = tempfile::tempdir().expect("backup dir");
    let archive = dir.path().join("quarry.dump");
    let backup = |core: &mut Core| {
        let job = core.result(
            "db/startBackup",
            with_route(
                json!({"profileId": "pg-backup", "config": config, "secret": secret,
                       "targetPath": archive}),
                route,
            ),
        );
        wait_job(core, job["jobId"].as_str().expect("job"))
    };
    let done = backup(core);
    assert_eq!(done["kind"], "finished", "{done}");
    let size = std::fs::metadata(&archive).expect("archive").len();
    assert_eq!(done["bytesWritten"], size);
    let collided = backup(core);
    assert_eq!(collided["kind"], "failed", "{collided}");
    assert_eq!(std::fs::metadata(&archive).expect("archive").len(), size);
    assert_eq!(
        std::fs::read_dir(dir.path()).expect("backup dir").count(),
        1,
        "staging files remain"
    );

    let mut target = config.clone();
    target["database"] = json!(restored_db);
    let restore = |core: &mut Core, target: &Value| {
        let job = core.result(
            "db/startRestore",
            with_route(
                json!({"profileId": "pg-restore", "config": target, "secret": secret,
                       "sourcePath": archive, "confirmed": true}),
                route,
            ),
        );
        wait_job(core, job["jobId"].as_str().expect("job"))
    };
    let done = restore(core, &target);
    assert_eq!(done["kind"], "finished", "{done}");
    let restored = core.result(
        "db/connect",
        with_route(
            json!({"profileId": "pg-restore", "config": target, "secret": secret}),
            route,
        ),
    )["sessionId"]
        .as_str()
        .expect("restored session")
        .to_owned();
    assert_eq!(
        query_rows(
            core,
            &restored,
            "SELECT o.id, o.email, CAST(o.credit AS text), CAST(f.id AS text), encode(f.body, 'hex')
             FROM quarry_backup.owners o LEFT JOIN quarry_backup.files f ON f.owner_id = o.id
             ORDER BY o.id"
        ),
        json!([
            [1, "a@example.test", "12.5000", "9007199254740993", "00ff7f80"],
            [2, "b@example.test", "99999999.9999", null, null]
        ])
    );
    // The sequence continues after the deleted row instead of reusing its ID.
    assert_eq!(
        query_rows(
            core,
            &restored,
            "INSERT INTO quarry_backup.owners (email, credit) VALUES ('d@example.test', 1) RETURNING id"
        ),
        json!([[4]])
    );
    for violation in [
        "INSERT INTO quarry_backup.owners (email, credit) VALUES ('e@example.test', -1)",
        "INSERT INTO quarry_backup.owners (email) VALUES ('a@example.test')",
        "INSERT INTO quarry_backup.files VALUES (1, 42, NULL)",
    ] {
        let execution = core.result(
            "db/execute",
            json!({"sessionId": restored, "sql": violation}),
        );
        let outcome = core.outcome(execution["queryId"].as_str().expect("query"));
        assert_eq!(outcome["kind"], "failed", "{violation}: {outcome}");
    }

    // Restoring over existing objects fails and the single transaction keeps
    // the database as it was.
    let failed = restore(core, &target);
    assert_eq!(failed["kind"], "failed", "{failed}");
    assert!(
        failed["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.contains(secret)),
        "{failed}"
    );
    assert_eq!(
        query_rows(core, &restored, "SELECT COUNT(*) FROM quarry_backup.owners"),
        json!([[3]])
    );
    let mut read_only = target.clone();
    read_only["readOnly"] = json!(true);
    let refused = core.call(
        "db/startRestore",
        with_route(
            json!({"profileId": "pg-restore-ro", "config": read_only, "secret": secret,
                   "sourcePath": archive, "confirmed": true}),
            route,
        ),
    );
    assert_eq!(
        refused["error"]["data"]["code"], "INVALID_PARAMS",
        "{refused}"
    );

    core.result("db/disconnect", json!({"sessionId": restored}));
    query_rows(
        core,
        &session,
        &format!("DROP DATABASE {restored_db}; DROP SCHEMA quarry_backup CASCADE"),
    );
    core.result("db/disconnect", json!({"sessionId": session}));
}

#[cfg(feature = "postgres")]
#[test]
fn postgres_backup_restore_round_trip() {
    let Some((config, secret)) = network_fixture("postgres", "QUARRY_TEST_POSTGRES_URL") else {
        return;
    };
    if !pg_tools_available() {
        return;
    }
    let storage = tempfile::tempdir().expect("storage");
    let mut core = Core::spawn();
    core.initialize_with(json!({"protocolVersion": 1, "globalStoragePath": storage.path()}));
    postgres_backup_restore(&mut core, &config, &secret, &json!({}));
    core.call("shutdown", Value::Null);
    core.notify("exit", Value::Null);
    let stderr = core.stderr();
    assert_eq!(core.finish().0, 0);
    assert!(!stderr.contains(secret.as_str()), "secret leaked to stderr");
    let pgpass = storage.path().join("pgpass");
    assert!(
        !pgpass.exists() || std::fs::read_dir(&pgpass).expect("pgpass").count() == 0,
        "ephemeral pgpass files remain"
    );
}

/// Disposable Docker resources removed on drop, even when an assertion fails.
#[cfg(all(unix, feature = "postgres"))]
struct DockerFixture {
    containers: Vec<String>,
    network: String,
}

#[cfg(all(unix, feature = "postgres"))]
impl DockerFixture {
    fn docker(args: &[&str]) -> String {
        let output = Command::new("docker")
            .args(args)
            .output()
            .expect("run docker");
        assert!(
            output.status.success(),
            "docker {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }
}

#[cfg(all(unix, feature = "postgres"))]
impl Drop for DockerFixture {
    fn drop(&mut self) {
        for container in &self.containers {
            let _ = Command::new("docker")
                .args(["rm", "-f", "-v", container])
                .output();
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.network])
            .output();
    }
}

#[cfg(all(unix, feature = "postgres"))]
fn fixture_certificates(directory: &std::path::Path, server_name: &str) {
    let openssl = |args: &[&str]| {
        let output = Command::new("openssl")
            .current_dir(directory)
            .args(args)
            .output()
            .expect("start OpenSSL");
        assert!(
            output.status.success(),
            "OpenSSL: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let ec = [
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
    ];
    let mut ca = vec!["req", "-x509"];
    ca.extend(ec);
    ca.extend([
        "-days",
        "1",
        "-subj",
        "/CN=Quarry Backup CA",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-keyout",
        "ca.key",
        "-out",
        "ca.pem",
    ]);
    openssl(&ca);
    std::fs::write(
        directory.join("server.ext"),
        format!("extendedKeyUsage=serverAuth\nsubjectAltName=DNS:{server_name}\n"),
    )
    .expect("extensions");
    let mut request = vec!["req", "-new"];
    request.extend(ec);
    let subject = format!("/CN={server_name}");
    request.extend([
        "-subj",
        &subject,
        "-keyout",
        "server.key",
        "-out",
        "server.csr",
    ]);
    openssl(&request);
    openssl(&[
        "x509",
        "-req",
        "-in",
        "server.csr",
        "-CA",
        "ca.pem",
        "-CAkey",
        "ca.key",
        "-CAcreateserial",
        "-days",
        "1",
        "-extfile",
        "server.ext",
        "-out",
        "server.pem",
    ]);
    // The container's postgres user copies the key into PGDATA and tightens it.
    std::fs::set_permissions(
        directory.join("server.key"),
        std::os::unix::fs::PermissionsExt::from_mode(0o644),
    )
    .expect("key mode");
}

/// Backs up and restores PostgreSQL through an SSH bastion with
/// `sslmode=verify-full`. The certificate names only the database's private
/// DNS name and the server rejects plain TCP, so success proves the tools
/// keep SNI and hostname checks while connecting to the local forward.
#[cfg(all(unix, feature = "postgres"))]
#[test]
#[ignore = "starts Docker containers and needs OpenSSL, pg_dump, and pg_restore"]
fn postgres_backup_restore_verify_full_over_ssh() {
    const DB_HOST: &str = "db.quarry.test";
    const SSH_PASSWORD: &str = "test-only-bastion-password";
    if !pg_tools_available() {
        return;
    }
    // Match the server to the client tools: pg_dump refuses newer servers.
    let tools = Command::new("pg_dump")
        .arg("--version")
        .output()
        .expect("pg_dump version");
    let major: u32 = String::from_utf8_lossy(&tools.stdout)
        .split_whitespace()
        .find_map(|token| token.split('.').next()?.parse().ok())
        .expect("pg_dump major version");
    let image = format!("postgres:{}-alpine", major.min(17));

    let certs = tempfile::tempdir().expect("certificates");
    fixture_certificates(certs.path(), DB_HOST);
    let init = certs.path().join("00-tls.sh");
    std::fs::write(
        &init,
        "#!/bin/sh\nset -eu\n\
         install -m 600 /certs/server.key \"$PGDATA/server.key\"\n\
         cp /certs/server.pem \"$PGDATA/server.pem\"\n\
         printf \"ssl = on\\nssl_cert_file = 'server.pem'\\nssl_key_file = 'server.key'\\n\" >> \"$PGDATA/postgresql.conf\"\n\
         { printf 'local all all trust\\nhostnossl all all all reject\\nhostssl all all all scram-sha-256\\n'; } > \"$PGDATA/pg_hba.conf\"\n",
    )
    .expect("init script");
    std::fs::set_permissions(&init, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("init mode");

    let suffix = std::process::id();
    let mut fixture = DockerFixture {
        containers: Vec::new(),
        network: format!("quarry-backup-{suffix}"),
    };
    DockerFixture::docker(&["network", "create", &fixture.network]);
    let certs_mount = format!("{}:/certs:ro", certs.path().display());
    let init_mount = format!(
        "{}:/docker-entrypoint-initdb.d/00-tls.sh:ro",
        init.display()
    );
    fixture.containers.push(DockerFixture::docker(&[
        "run",
        "-d",
        "--network",
        &fixture.network,
        "--network-alias",
        DB_HOST,
        "-e",
        "POSTGRES_USER=quarry",
        "-e",
        "POSTGRES_PASSWORD=disposable",
        "-e",
        "POSTGRES_DB=quarry",
        "-v",
        &certs_mount,
        "-v",
        &init_mount,
        &image,
    ]));
    fixture.containers.push(DockerFixture::docker(&[
        "run",
        "-d",
        "--network",
        &fixture.network,
        "-p",
        "127.0.0.1::22",
        "--entrypoint",
        "/bin/sh",
        "alpine:3.23",
        "-ec",
        "apk add --no-cache openssh-server >/dev/null; adduser -D -s /bin/sh quarry; \
         echo 'quarry:test-only-bastion-password' | chpasswd; ssh-keygen -A; \
         exec /usr/sbin/sshd -D -e -o PasswordAuthentication=yes -o AllowTcpForwarding=local",
    ]));
    let ssh_port: u16 = DockerFixture::docker(&["port", &fixture.containers[1], "22/tcp"])
        .rsplit(':')
        .next()
        .and_then(|port| port.parse().ok())
        .expect("bastion port");

    let storage = tempfile::tempdir().expect("storage");
    let mut core = Core::spawn();
    core.initialize_with(json!({"protocolVersion": 1, "globalStoragePath": storage.path()}));
    let config = json!({
        "driver": "postgres", "host": DB_HOST, "port": 5432, "user": "quarry",
        "database": "quarry",
        "tls": {"mode": "verify-full", "caFile": certs.path().join("ca.pem")}
    });
    let mut route = json!({
        "ssh": {"host": "127.0.0.1", "port": ssh_port, "user": "quarry",
                "authentication": "password"},
        "sshSecret": SSH_PASSWORD
    });
    // Wait for the bastion, the database, and its TLS restart; the first
    // successful handshake returns the unknown host key for confirmation.
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let response = core.call(
            "db/testConnection",
            with_route(json!({"config": config, "secret": "disposable"}), &route),
        );
        if let Some(fingerprint) = response["error"]["data"]["sshFingerprint"].as_str() {
            route["approvedSshFingerprint"] = json!(fingerprint);
        } else if response["result"]["tlsActive"] == true {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "fixture never became ready: {response}"
        );
        thread::sleep(Duration::from_millis(500));
    }
    // Plain TCP is rejected, so later success really used TLS.
    let mut plain = config.clone();
    plain["tls"] = json!({"mode": "disable"});
    assert!(
        core.call(
            "db/testConnection",
            with_route(json!({"config": plain, "secret": "disposable"}), &route),
        )["error"]
            .is_object()
    );
    postgres_backup_restore(&mut core, &config, "disposable", &route);

    core.call("shutdown", Value::Null);
    core.notify("exit", Value::Null);
    let stderr = core.stderr();
    assert_eq!(core.finish().0, 0);
    assert!(
        !stderr.contains(SSH_PASSWORD),
        "SSH secret leaked to stderr"
    );
    assert!(
        !stderr.contains("disposable"),
        "database secret leaked to stderr"
    );
}
