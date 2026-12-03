# Rust-Powered VS Code Database Client — Blueprint

Nov 30, 2026 · Rifki Fajar Ramadhani

## 1. Goals, requirements and constraints

**Recommendation in one line:** a thin TypeScript VS Code extension that talks over JSON-RPC (stdio) to a Rust sidecar binary (`dbcored`). All connection handling, query execution, streaming, schema introspection, SQL/DDL generation, and result buffering run in Rust. The UI runs in TypeScript plus a shared multi-entry React webview layer: v1 ships the results grid with native VS Code dialogs, and Phase 3 adds GUI-first editor tabs (Connection Editor, Table Data View, Table Designer, Export/Import/Backup, and Query History) inspired by `database-client.com`. The rest of this doc explains why and how.

**Why Rust at all:** VS Code extensions *must* have a JS/TS entry point. Rust earns its place here through (a) predictable memory use on 1M+ row result sets, (b) real concurrency for many connections and cancellable queries, (c) mature drivers (`tokio-postgres`, `mysql_async`, `rusqlite`, `tiberius`), and (d) a core you can reuse later in a CLI, a JetBrains plugin or a Tauri app. If none of those matter to you, a pure-TS extension is simpler. Be honest with yourself about that.

### Functional requirements (MVP)

- Save, edit and test connections (PostgreSQL, MySQL/MariaDB, SQLite first)
- Schema explorer tree: databases → schemas → tables/views → columns, indexes, FKs
- Run SQL from a `.sql` editor: current statement, selection, or the whole file
- Result grid that stays smooth at 1M rows (virtualized, paged from Rust)
- Cancel a running query
- Export results to CSV / JSON
- Query history per connection

### Non-functional requirements

| Concern | Target |
| --- | --- |
| First rows on screen | < 200 ms after the server returns them |
| Extension activation cost | < 50 ms (lazy-spawn the sidecar) |
| Memory for a 1M-row result | Bounded by a spill-to-disk buffer, not by row count |
| Sidecar crash | Extension detects it, restarts it, marks sessions as lost; never hangs VS Code |
| Platforms | win32-x64, win32-arm64, darwin-x64, darwin-arm64, linux-x64, linux-arm64, alpine-x64 |
| Remote | Works in Remote-SSH, WSL, Dev Containers and Codespaces (the sidecar runs on the remote side) |

### Non-goals for v1 (and permanent scope boundaries)

- **Deferred past v1 (scheduled for Phase 3):** GUI Connection Editor, editor-tab Table Data View with visual filter/sort and inline PK-based editing, Visual Table Designer with dialect DDL preview, and GUI Export/Import/Backup and History workspaces.
- **Deferred past Phase 3 (v3+):** ER diagram viewer, mock data generator, visual query builder, data diffing, and `EXPLAIN` plan visualizer.
- **Out of scope for the relational core:** turning Quarry into a 40-engine infrastructure suite (NoSQL engines like Mongo/Redis, Kafka/RabbitMQ, Docker, SFTP/SSH terminal). Design the driver trait cleanly, but keep Quarry focused on being a fast, rock-solid relational database client rather than duplicating broad multi-protocol tool suites.
- **Running in vscode.dev (the browser host):** requires a WASM build, which native TCP/TLS database drivers cannot do today.

### Assumptions

- Solo developer or a small team, side project growing toward a public Marketplace release
- Typical results under 100k rows, but the 10M-row `SELECT *` must not crash anything

## 2. Architecture: options and the choice

Run Rust as a **separate sidecar process**. It speaks the LSP base protocol (JSON-RPC 2.0 with Content-Length framing) over stdio, and adds custom `db/*` methods. `vscode-languageclient` manages it from the extension. That one library gives you process spawn, restart-on-crash, request/response correlation, cancellation and tracing for free. Later it also gives you SQL completion and diagnostics through the same process.

```mermaid
flowchart TB
    subgraph VSC["VS Code window · extension host (TypeScript)"]
        WV["Results WebviewView<br/>virtual grid, paging"]
        GUI["GUI WebviewPanels (Phase 3)<br/>Connection Editor, Table Data View,<br/>Table Designer, Import/Export/Backup"]
        TREE["Tree + commands<br/>explorer, groups, Run lens"]
        SEC["SecretStorage<br/>OS keychain"]
        CC["CoreClient<br/>spawn, restart, RPC"]
    end
    subgraph CORE["dbcored · Rust sidecar process (tokio)"]
        TR["Transport<br/>LSP + db/* methods"]
        SM["SessionManager<br/>one actor per session"]
        RS["ResultStore<br/>memory, spill, cap"]
        JM["JobManager (Phase 3)<br/>import, backup, restore"]
        IN["Introspector<br/>own metadata conn"]
        SQL["dbcore-sql<br/>split, classify, DML/DDL plan"]
        PG["Postgres driver<br/>tokio-postgres"]
        MY["MySQL driver<br/>mysql_async"]
        SL["SQLite driver<br/>rusqlite"]
        SSH["SSH tunnel<br/>russh, local forward"]
    end
    PGDB[("PostgreSQL")]
    MYDB[("MySQL / MariaDB")]
    SLDB[("SQLite file")]

    CC -- "JSON-RPC over stdio (LSP framing + db/*)" --> TR
    PG -- "TCP + TLS (rustls)" --> PGDB
    MY --> MYDB
    SL -- "local file" --> SLDB
```

Everything below the stdio link is Rust. No webview ever talks to the sidecar directly: every GUI operation goes webview → validated extension host handler → `db/*` RPC → `dbcored`.

| Option | How it works | Pros | Cons | Verdict |
| --- | --- | --- | --- | --- |
| **A. Sidecar over stdio (LSP + custom methods)** | Extension spawns `dbcored`, talks JSON-RPC | Crash isolation, full tokio and native drivers, works in Remote/WSL, reusable outside VS Code, easy to debug standalone | Serialization cost, one binary per platform, a process to manage | **Recommended** |
| B. Native Node addon (`napi-rs`) | Rust compiled to a `.node` file, loaded in the extension host | No IPC hop, direct calls | A panic or segfault kills the *shared* extension host (every extension dies). Blocking work must be kept off the JS thread by hand. Harder to reuse | Reject for v1 |
| C. WASM in the extension host | Rust compiled to `wasm32-wasip*` | One artifact for all platforms, could run on vscode.dev | No usable raw TCP/TLS sockets from WASM in VS Code today, so drivers don't work. Threading is limited | Reject |
| D. Plain JSON-RPC sidecar, no LSP | Like A, but your own framing and client | Full control | You rebuild what `vscode-languageclient` already does | Only if LSP framing ever gets in the way |

**Why not a local HTTP/gRPC server?** It means opening a TCP port, which brings port conflicts, firewall prompts, and a local attack surface that needs auth. Stdio is private to the parent process. Use HTTP only if several VS Code windows must share one engine, and you don't need that.

**Process model:** one sidecar per VS Code window, spawned lazily on the first connect or explorer expand. Many DB sessions are multiplexed inside it. Set `extensionKind: ["workspace"]` so that in Remote-SSH, WSL or a container the sidecar runs where the database is reachable.

## 3. Rust core design

The core is a Cargo workspace laid out in Clean Architecture layers. The domain knows nothing about VS Code, JSON-RPC or any specific database. Drivers and transport are adapters at the edge.

### Repository layout

```
dbclient/
├─ Cargo.toml                 # workspace
├─ crates/
│  ├─ dbcore-domain/          # entities, CellValue, errors, ports (traits). No IO, no tokio.
│  ├─ dbcore-engine/          # use cases: SessionManager, QueryExecutor, ResultStore, Introspector
│  ├─ dbcore-sql/             # dialect-aware statement splitter, destructive-stmt detection
│  ├─ dbcore-driver-postgres/ # tokio-postgres adapter
│  ├─ dbcore-driver-mysql/    # mysql_async adapter
│  ├─ dbcore-driver-sqlite/   # rusqlite adapter (runs on spawn_blocking)
│  ├─ dbcore-tunnel/          # SSH tunnel (russh)
│  ├─ dbcore-protocol/        # wire DTOs (serde) + TS type generation
│  └─ dbcored/                # binary: LSP/JSON-RPC transport, wiring, tracing
├─ extension/                 # TypeScript VS Code extension
│  ├─ src/
│  └─ webview-grid/           # React webview bundle (evolves to multi-entry GUI surfaces in Phase 3)
└─ .github/workflows/
```

Dependency rule: `dbcored → engine → domain`, and `driver-* → domain`. The engine never imports a driver crate. `dbcored` registers drivers in a `DriverRegistry` at startup. Put each driver behind a Cargo feature, so you can build a slim binary.

### Driver port (the core abstraction)

```rust
#[async_trait]
pub trait DatabaseDriver: Send + Sync + 'static {
    fn kind(&self) -> DriverKind;
    fn capabilities(&self) -> Capabilities; // tx support, schemas, cancel, explain…
    async fn connect(&self, cfg: &ConnectConfig, secret: Secret)
        -> Result<Box<dyn DbConnection>, DbError>;
}

#[async_trait]
pub trait DbConnection: Send {
    /// Grab BEFORE executing: cancel needs a side channel while the conn is busy.
    fn cancel_handle(&mut self) -> Arc<dyn CancelHandle>;

    /// Streams rows into the sink; the sink applies backpressure.
    async fn execute_query(&mut self, stmt: &Statement, sink: &mut dyn RowSink)
        -> Result<ExecSummary, DbError>;

    async fn introspect(&mut self, q: IntrospectQuery)
        -> Result<Vec<SchemaNode>, DbError>;
    async fn ping(&mut self) -> Result<(), DbError>;
}

#[async_trait]
pub trait CancelHandle: Send + Sync {
    async fn cancel(&self) -> Result<(), DbError>;
}

#[async_trait]
pub trait RowSink: Send {
    async fn columns(&mut self, cols: Vec<ColumnMeta>) -> Result<(), SinkError>;
    async fn row(&mut self, row: ResultRow) -> Result<(), SinkError>; // Err = stop (cap hit / cancelled)
}
```

Cancellation is engine-specific, and that is why it is a separate handle. PostgreSQL sends a cancel request on a *new* socket (`tokio_postgres::CancelToken`). MySQL runs `KILL QUERY <id>` from a second connection. SQLite calls `InterruptHandle::interrupt()`. A design that only drops the future leaves the query running on the server.

### Why native drivers instead of `sqlx`

`sqlx` is excellent for apps whose queries are known at compile time. A database client runs *arbitrary* SQL with unknown result types. It needs raw type OIDs, server notices, multiple result sets, and engine-specific cancel. `sqlx::Any` hides most of that. Native drivers behind your own trait cost more code but give you full fidelity. Re-check this choice if `sqlx` gains a lower-level escape hatch.

### Concurrency model: one actor per session

Each DB session is a tokio task that owns its `Box<dyn DbConnection>` and reads commands from an `mpsc` channel. No `Mutex` wraps a connection. Commands are serialized by the channel, which is exactly the semantics of a single DB connection.

- `SessionManager`: `HashMap<SessionId, SessionHandle>`, where a handle holds the command sender and the current `CancelHandle`
- Explorer introspection uses a **separate metadata connection** per profile. Expanding the tree never waits behind a 10-minute query
- Every request carries a deadline. Connect and introspect default to 15 s; user queries have no default timeout
- Keep `panic = "unwind"`, and wrap each session task so a panic marks that one session as failed instead of killing the process

### Domain value model

```rust
pub enum CellValue {
    Null, Bool(bool), Int(i64), Float(f64),
    Decimal(String),      // never f64: money must not round
    Text(String), Bytes(Bytes), Json(String), Uuid(Uuid),
    Date(NaiveDate), Time(NaiveTime),
    Timestamp(NaiveDateTime), TimestampTz(DateTime<FixedOffset>),
    Array(Vec<CellValue>),
    Other { type_name: String, text: String }, // unknown/extension types: show text, don't fail
}
```

The `Other` variant matters. PostGIS, `hstore`, enums and custom domains will show up, and the client must display them rather than error.

## 4. Protocol between extension and core

The protocol is **command plus pull**. `db/execute` returns at once with a `queryId`. Progress arrives as notifications. Rows are *pulled* in pages by whoever is showing them. Rows are never pushed wholesale, so a 10M-row result can't flood the pipe or the extension host's heap.

### Methods

| Method | Kind | Params → Result |
| --- | --- | --- |
| `initialize` | request (LSP) | client info, `protocolVersion` → server capabilities, supported drivers |
| `db/connect` | request | `{profile, secret}` → `{sessionId, serverVersion, capabilities}` |
| `db/disconnect` | request | `{sessionId}` → `{}` |
| `db/execute` | request | `{sessionId, sql, range?, options}` → `{queryId}` (returns immediately) |
| `db/split` | request | `{driver, sql}` → `TextRange[]` (UTF-16 offsets for editor actions) |
| `db/queryEvent` | notification (core → ext) | `{queryId, kind: started \| columns \| progress \| statementDone \| finished \| failed, ...}` |
| `db/fetchRows` | request | `{resultId, offset, limit ≤ 2000}` → `{rows, totalKnown, complete}` |
| `db/cancel` | request | `{queryId}` → `{}` (idempotent) |
| `db/introspect` | request | `{sessionId, path}` → `SchemaNode[]` (one tree level on the session’s separate metadata connection) |
| `db/export` | request | `{resultId, format: csv \| json \| sql, targetPath}` → `{rowsWritten}` (Rust writes the file; rows never cross into JS) |
| `db/disposeResult` | notification | `{resultId}`: frees memory and spill files |
| `$/cancelRequest` | notification (LSP) | cancels slow requests such as introspect |

Clients can set `structuredPreviews: true` on `db/fetchRows` to receive structured long-text previews. Other clients receive those previews as strings.

### Additive Phase 3 methods (GUI workspace and background jobs)

Phase 3 keeps the existing protocol major version and adds structured RPCs so GUI panels never assemble raw SQL strings or run heavy file I/O in TypeScript:

| Method | Kind | Params → Result |
| --- | --- | --- |
| `db/testConnection` | request | `{config, secret?, ssh?, sshSecret?, approvedSshFingerprint?}` → `{serverVersion, latencyMs, tlsActive}` (connects, pings, and closes without registering a live session) |
| `db/browseTable` | request | `{sessionId, path, filters?, sort?, limit?, offset?}` → `{queryId, sql}` (builds dialect-safe quoted SQL in Rust and streams into `ResultStore`) |
| `db/describeTable` | request | `{sessionId, path}` → `{table, columns, primaryKey, indexes, foreignKeys, constraints, ddl}` (runs on the separate metadata connection) |
| `db/planTableEdits` | request | `{sessionId, path, edits[]}` → `{statements[], destructive, summary}` (validates PK identity and renders dialect-correct DML preview) |
| `db/applyTableEdits` | request | `{sessionId, path, edits[], confirmed?}` → `{inserted, updated, deleted, elapsedMs}` (runs parameterized DML inside one transaction; rolls back on error) |
| `db/planTableDdl` | request | `{sessionId, operation}` → `{statements[], destructive, warnings[]}` (generates dialect-correct `CREATE`/`ALTER`/`DROP`/`TRUNCATE` SQL preview for the Table Designer and object forms) |
| `db/importData` | request | `{sessionId, path, format: csv \| json, sourcePath, mapping, options}` → `{jobId}` (streams workspace file into batched transactional inserts in Rust) |
| `db/startBackup` / `db/startRestore` | request | `{profileId, config, secret?, ssh?, ..., targetPath \| sourcePath, options}` → `{jobId}` (async engine-native backup/restore under `JobManager`) |
| `db/cancelJob` | request | `{jobId}` → `{}` (idempotent cancellation of import/backup/restore jobs) |
| `db/jobEvent` | notification (core → ext) | `{jobId, kind: started \| progress \| finished \| failed \| cancelled, ...}` (throttled at most every 200 ms; terminal events immediate) |

### Flow of one query

1. User presses Ctrl+Enter. The extension finds the statement under the cursor and sends `db/execute`.
2. The core splits the script into statements and creates one `resultId` per statement that returns rows.
3. The core replies with the query ID before emitting any events for it. It emits `columns`, then `progress` (row count, elapsed) at most every 100 ms.
4. The webview asks for rows 0–199 through the extension, then more as the user scrolls.
5. `finished` carries the summary: rows, affected count, duration, notices, truncated flag.

### Contract rules

- **Single source of truth:** DTOs live in `dbcore-protocol`, and TypeScript types are generated from them (`ts-rs` or `specta`) in CI. A diff in the generated file fails the build. That kills a whole class of "field renamed on one side" bugs.
- **Versioning:** an integer `protocolVersion` in `initialize`. Additive changes only within a major version. The extension refuses a binary that is too old, which matters if you ever let users point at a custom binary.
- **Wire encoding:** start with JSON. Send rows as arrays (`[[1,"a"],[2,"b"]]`), never as objects with repeated keys. Send `i64` above 2^53 and decimals as strings. Move row pages to MessagePack only if profiling shows JSON is the bottleneck. With 200-row pages it rarely is.
- **Errors:** JSON-RPC error with a stable `data.code`: `AUTH_FAILED`, `NETWORK`, `TLS`, `TIMEOUT`, `SQL_ERROR` (with `sqlstate`, `position`), `CANCELLED`, `SESSION_LOST`, `INTERNAL`. The UI branches on codes, never on message text.

## 5. VS Code extension side

The TypeScript layer stays thin. It owns UI, user settings and secrets, and it routes messages. It holds no query logic and no row data beyond the page on screen. If you catch yourself writing SQL parsing in TS, it belongs in Rust.

### Components

| Component | VS Code API | Responsibility |
| --- | --- | --- |
| `CoreClient` | `vscode-languageclient` | Spawns `dbcored`, restarts it on crash, exposes typed `db/*` calls |
| `ConnectionStore` | `globalState` + `SecretStorage` | Profiles (non-secret) and groups in state, passwords and keys in the OS keychain |
| `ConnectionsView` | `TreeDataProvider` in the Activity Bar | Groups → connections → schemas → tables → columns, with quick filter and object actions |
| `ConnectionEditor` (Phase 3) | `WebviewPanel` (editor tab) | Unified GUI connection form, URI paste, TLS/SSH tabs, host file pickers, live Test Connection |
| `TableDataView` (Phase 3) | `WebviewPanel` (editor tab) | Dedicated multi-tab table browser (Glide grid), visual filter/sort bar, cell inspector, staged inline PK editing |
| `TableDesigner` (Phase 3) | `WebviewPanel` (editor tab) | Visual Create/Alter Table editor, indexes/FKs, DDL viewer, and Rust-generated SQL preview |
| `QueryRunner` | Commands, `CodeLensProvider` | Open bound SQL editors and run statements from the editor toolbar, keybinding, or CodeLens |
| `ResultsPanel` | `WebviewView` in the panel area | Hosts the SQL query result grid; relays `fetchRows` between the webview and the core |
| `StatusBar` | `StatusBarItem` | Active connection for this editor, running-query spinner, transaction badge, Cancel |
| `HistoryStore` | `globalStorageUri` (SQLite or JSONL) | Last N queries + saved snippets per profile, backed by a searchable GUI panel in Phase 3 |

**Binding editors to connections:** keep a map of `document.uri → profileId`, persisted in `workspaceState`. Show the binding in the status bar. Running a query on an unbound `.sql` file opens a quick pick. This is the UX detail people notice most.

The explorer's **New Query** action binds an untitled editor to the selected
connection. **Browse Rows** opens a separate editor with a qualified `SELECT`
limited to 200 rows and runs it through the standard query pipeline. The editor
shows the generated SQL. User-authored statements keep their original text.

### Result grid (webview)

- **Grid engine:** use a canvas-based virtual grid. Glide Data Grid is built for millions of rows; AG Grid Community is the alternative. DOM-per-cell tables fall over around 50k cells. The webview only renders the visible window and asks for missing pages.
- **Data path:** webview → `postMessage` → extension → `db/fetchRows` → core. The webview never talks to the sidecar directly. Keep an LRU of about 20 pages in the webview and drop the rest.
- **Theming:** use only `--vscode-*` CSS variables, so light, dark and high-contrast themes work with no extra code.
- **Security:** strict CSP with a nonce, `localResourceRoots` limited to the bundled assets, no remote scripts. Cell values render as text, never as HTML. A `<script>` in a varchar column must stay a string.
- **Lifecycle:** avoid `retainContextWhenHidden` because it costs memory per panel. Keep grid state (scroll position, column widths) in `vscode.setState`, and refetch pages when the panel is shown again.
- **Multiple result sets:** a script with three SELECTs shows three tabs inside one panel, plus a Messages tab for notices, affected rows and errors.

### GUI workspace architecture (Phase 3)

Phase 0–2 proved the core using native VS Code `QuickPick`/`InputBox` flows (for example, a 15+ step dialog sequence to configure a Postgres connection with TLS and SSH) and a single bottom `ResultsPanel`. Inspired by `database-client.com`, Phase 3 replaces brittle multi-step native dialogs with dedicated editor-area GUI `WebviewPanel`s while preserving Quarry's security and Rust-ownership boundaries.

#### Frontend packaging trade-offs

| Option | How it works | Pros | Cons | Verdict |
| --- | --- | --- | --- | --- |
| A. Separate frontend package per webview | `webview-grid/`, `webview-connection/`, `webview-designer/`, ... | Complete isolation per surface | Duplicated build configs, lockfile/dependency drift, inconsistent styling and message schemas | Reject |
| **B. Single multi-entry React webview package** | One workspace package with shared `--vscode-*` UI primitives and per-surface esbuild entrypoints (`grid.js`, `connection.js`, `table-view.js`, `table-designer.js`, `ops.js`) | Shared design system, shared strict `postMessage` validators, lightweight bundles for forms (Glide Data Grid stays out of the connection form) | Requires discipline to keep shared primitives small and decoupled from grid code | **Recommended** |
| C. Single monolithic SPA bundle | One JS bundle loaded by every webview, routed by panel kind | Simplest bundler config | Ships canvas grid code into simple forms, slower webview startup and larger memory footprint | Reject |

#### Non-negotiable GUI invariants

1. **Zero-secret webview boundary:** When opening the Connection Editor for an existing profile, the extension host sends only boolean presence indicators (`hasSavedPassword`, `hasSavedSshSecret`)—never the stored password, passphrase, or token. Newly typed secrets travel webview → extension host only on explicit **Save** or **Test Connection**, are stripped immediately from form state after saving, and are **never** stored in `vscode.setState` or logged.
2. **Host-mediated file pickers:** Webviews never trust raw user-typed local paths alone or attempt direct filesystem access. File browse buttons (SQLite file, TLS CA/cert/key, SSH private key, CSV/JSON import, backup target) send a typed request to the extension host, which opens a remote-aware `vscode.window.showOpenDialog`/`showSaveDialog` and validates paths with `resolveCoreHostPath`.
3. **Rust-generated SQL and mandatory preview before mutation:** Inline grid edits, Table Designer alterations, and destructive object operations (`DROP`, `TRUNCATE`, `ALTER`) send structured intent to `dbcored`, receive dialect-correct SQL previews back, and require explicit user confirmation. Read-only profiles disable mutation controls in the UI and remain enforced at the database session level; production profiles trigger `dbclient.confirmDestructive` warnings.
4. **Bounded lifecycle and memory:** All GUI `WebviewPanel`s keep `retainContextWhenHidden: false`, persist only non-secret UI state (selected tab, filter inputs, column widths, unsaved form draft excluding secrets) in `vscode.setState`, and send `db/disposeResult` whenever a Table Data View tab is closed.
5. **Keyboard-first fallback stays intact:** Fast Command Palette / QuickPick commands (`Open SQLite Database`, `Select Connection`, `Run Statement`) remain available alongside GUI panels so keyboard-driven workflows never regress.

### Settings worth having from day one

- `dbclient.results.pageSize` (default 200), `dbclient.results.maxRows` (default 1,000,000), `dbclient.results.maxMemoryMB` (default 256)
- `dbclient.confirmDestructive`: `always` / `productionOnly` / `never`
- `dbclient.core.path`: override the binary, for development builds
- `dbclient.core.logLevel`: passed to the sidecar as `RUST_LOG`

## 6. Data handling: streaming, paging, large results

Drain the result from the database into a Rust-side `ResultStore` as fast as possible. Keep it in memory up to a budget, spill to a temp file beyond that, and stop at a hard cap. The DB connection is freed quickly, and memory stays bounded whatever the row count.

### Where should rows live?

| Strategy | Memory | DB impact | Complexity | Verdict |
| --- | --- | --- | --- | --- |
| **A. Drain into a store with spill to disk** | Bounded by budget | Connection freed fast; no open transaction | Medium | **Recommended default** |
| B. Server-side cursor, fetch on scroll | Tiny | Holds a transaction (and possibly locks and snapshot bloat) open for as long as the grid is open | Medium, engine-specific | Opt-in later for huge exploratory reads |
| C. Rewrite SQL with `LIMIT` | Tiny | Low | Looks simple, but breaks on CTEs, `UNION`, vendor syntax and DML | Avoid; never rewrite user SQL silently |

### ResultStore design

- Chunks of 1,024 rows. The first chunks stay in memory until `maxMemoryMB` is reached.
- After that, chunks are appended to a temp file under the extension's `globalStorageUri` (passed in at `initialize`). An in-memory index `chunk_no → file offset` makes `fetchRows(offset, limit)` an O(1) seek. A simple length-prefixed `bincode` or `postcard` chunk format is enough. Arrow IPC is overkill until you add analytics features.
- At `maxRows`, the sink returns `Err(CapReached)`. The driver stops reading and issues a cancel, and the result is marked `truncated: true`. The UI says "Showing first 1,000,000 rows".
- Backpressure is natural: `RowSink::row` is `async`, so a slow disk slows the DB read instead of growing a queue.
- Results are freed on `disposeResult`, when their session closes, or by an LRU over all results (for example, keep the last 20).

### Statement handling

- **Splitting** is dialect-aware and lexer-based, in `dbcore-sql`. It must respect strings, comments, Postgres `$$` dollar quoting, MySQL `DELIMITER` and T-SQL `GO`. Don't try to fully parse SQL to split it: a full parser fails on valid vendor syntax. `sqlparser-rs` is still useful to *classify* a statement (SELECT vs DML vs DDL) when it can parse it.
- **PostgreSQL:** use the extended protocol per statement (`query_raw` with no params) to get typed columns and streaming. Fall back to the simple protocol for statements that can't be prepared, and render those results as text.
- **Transactions:** default to auto-commit. Offer a manual-transaction mode per session, with Commit and Rollback in the status bar, and show a warning badge while a transaction is open.

### Type mapping (wire → grid)

| DB type family | Wire value | Grid display |
| --- | --- | --- |
| Integers up to 2^53 | JSON number | right-aligned |
| `bigint` above 2^53, `numeric`/`decimal` | string | right-aligned, exact |
| `timestamp`, `timestamptz`, `date` | ISO-8601 string | formatted; tz kept as sent by the server |
| `bytea` / `BLOB` | `{len, preview_hex}` (first 64 bytes) | `<binary 12.4 KB>`, full value on demand |
| `json` / `jsonb` | string | truncated, with a JSON viewer on click |
| Arrays, composites, unknown types | text from the server | as text |
| `NULL` | `null` | dimmed `NULL`, distinct from an empty string |

Large cells (over 64 KB) are cut in the page payload and fetched whole on demand. One 50 MB text cell must not freeze the grid.

## 7. Security: credentials, TLS, SSH, safety rails

Secrets live only in VS Code `SecretStorage` (the OS keychain). They go to Rust over the stdio pipe for each connect, and they are never written to disk, logs, command-line arguments or environment variables. A database client holds the keys to production, so treat it like one.

### Credentials

- Profiles in `globalState` hold host, port, user, database and options. Passwords, key passphrases and tokens go in `SecretStorage` under `dbclient.secret.<profileId>`.
- Why not the Rust `keyring` crate: in Remote-SSH the sidecar runs on the remote host, which often has no keychain. `SecretStorage` works through the UI side in every remote scenario.
- In Rust, wrap secrets in `secrecy::SecretString` (zeroized on drop, redacted in `Debug`). Add a test asserting that `format!("{:?}", cfg)` never contains the password.
- Never pass secrets as process arguments or environment variables: other local users can read them through `ps` or `/proc`.
- Support `.pgpass`, `~/.my.cnf` and IAM or cloud token auth later, as pluggable `CredentialProvider`s.

### TLS

- Use `rustls` with `rustls-platform-verifier`, so certificates are checked against the OS trust store. That makes corporate CAs work without extra configuration.
- Expose the standard modes: `disable`, `prefer`, `require`, `verify-ca`, `verify-full`, plus custom CA, client cert and client key files. Default new profiles to `verify-full` for remote hosts and `prefer` for localhost.
- Show a lock icon or a warning in the tree for each connection's TLS state.

### SSH tunnels

- Run tunnels in-process with `russh` (pure Rust, async), so users don't depend on an `ssh` binary on Windows. Bind a local forward to `127.0.0.1:0` and point the driver at it.
- MVP: password, private key (with passphrase) and ssh-agent auth. Defer `~/.ssh/config` parsing, ProxyJump and jump-host chains to v2.
- Pin host keys: verify against `known_hosts`. On first connect, show the fingerprint and ask the user (trust on first use). Never accept unknown keys silently.

### Safety rails for production

- Each profile has an environment tag (`dev` / `staging` / `production`) with a colour in the tree and the status bar.
- On production profiles, `dbcore-sql` flags `UPDATE`/`DELETE` without `WHERE`, `DROP`, `TRUNCATE` and `ALTER`, and the extension asks for confirmation.
- A read-only profile option: start the session with `SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY` (Postgres) or `SET SESSION TRANSACTION READ ONLY` (MySQL). The database enforces it, not your parser.

### Logging and privacy

- Never log SQL text or parameter values by default. A `trace` level can include them, behind an explicit setting with a warning.
- Respect `vscode.env.isTelemetryEnabled`. If you add telemetry, send counts and durations only, never SQL, schema names or hostnames.

## 8. Packaging, distribution, CI

Ship **platform-specific VSIX packages** (`vsce package --target <platform>`), each holding exactly one prebuilt `dbcored` binary. The Marketplace and Open VSX serve the right one automatically. Users get no download at first run, and installs work offline and behind proxies.

### Build matrix

| VSIX target | Rust target | How |
| --- | --- | --- |
| `linux-x64` | `x86_64-unknown-linux-gnu` | native runner; build on an old glibc base (or use `cargo zigbuild`) so it runs on older distros |
| `linux-arm64` | `aarch64-unknown-linux-gnu` | `cross` or `cargo zigbuild` |
| `alpine-x64` | `x86_64-unknown-linux-musl` | `cross`; fully static |
| `darwin-x64` / `darwin-arm64` | `x86_64-` / `aarch64-apple-darwin` | macOS runner |
| `win32-x64` / `win32-arm64` | `x86_64-` / `aarch64-pc-windows-msvc` | Windows runner |

Use `rustls` everywhere instead of OpenSSL. That one choice removes most cross-compilation pain and all "libssl.so.1.1 not found" bug reports.

### Binary size and startup

- Release profile: `lto = "thin"`, `codegen-units = 1`, `strip = true`, `opt-level = 3`. Keep `panic = "unwind"` (section 3).
- Expect roughly 10–20 MB with three drivers. Measure it in CI and fail on large regressions.
- The sidecar should answer `initialize` in under 50 ms. Don't open connections or warm caches at startup.

### CI pipeline (GitHub Actions)

1. **PR checks:** `cargo fmt --check`, `clippy -D warnings`, `cargo test`, `cargo deny` (licences and advisories), TS lint and unit tests, and the generated-types diff check.
2. **Integration:** driver tests against real databases in service containers (Postgres 13–17, MySQL 8, MariaDB, SQLite).
3. **Release on tag:** build and smoke-test the selected VSIX packages. The first Linux release publishes three Linux packages to the Marketplace and GitHub. Full releases build seven packages, sign and verify the macOS and Windows sidecars, and publish to both registries and GitHub. GitHub releases include checksums. See the [release runbook](release.md).

### Dev loop

- Set `dbclient.core.path` to the absolute path of your development `target/debug/dbcored`. Rebuild Rust and run "Restart Core" without repackaging.
- Keep a small CLI mode (`dbcored --stdio` vs `dbcored repl`) to drive the core by hand. This is very useful when debugging a driver without VS Code.

## 9. Testing and observability

Put most of the testing effort into the Rust core against real databases. That is where the bugs that lose user trust live: wrong types, stuck cancels, leaked connections. Keep VS Code UI tests few and focused on wiring.

### Test pyramid

| Layer | Tool | What it proves |
| --- | --- | --- |
| Domain and SQL splitter | `cargo test`, `proptest`, `cargo-fuzz` | Splitter never panics; round-trips strings, comments, `$$` quoting and `DELIMITER` |
| Engine with a fake driver | `cargo test` + an in-memory `FakeDriver` | Cancel, cap, spill, LRU eviction and session-failure handling, with no DB needed |
| Driver integration | `testcontainers` (Rust) | Type mapping for every type family, cancel actually stops the server-side query, TLS modes, auth errors map to the right codes |
| Protocol contract | Golden JSON fixtures | Wire shapes don't drift; old fixtures still parse (backward compatibility) |
| Extension end-to-end | `@vscode/test-electron` | Activation, connect, run, cancel, sidecar crash and restart |
| Grid | Playwright against a static harness with mocked pages | Scroll through 1M rows, copy, resize, theme switch |

Two tests worth writing on day one: (1) start `SELECT pg_sleep(60)`, cancel it, and assert that `pg_stat_activity` no longer shows it within 2 s; (2) `SELECT generate_series(1, 5000000)` with `maxRows = 1000000`, and assert that the process RSS stays under budget and the result is marked truncated.

### Observability

- Use `tracing` in Rust with spans per request (`method`, `session_id`, `query_id`, duration), written to **stderr** as JSON lines. stdout is reserved for the protocol, so a stray `println!` corrupts it. Add a lint or test to catch that.
- The extension pipes stderr into an Output channel named "DB Client: Core". `vscode-languageclient` can also trace the JSON-RPC traffic into its own channel.
- Show the duration and row count for each query in the results panel and status bar. Users treat this as a feature, and you get it as free debug data.
- A "DB Client: Collect Diagnostics" command bundles versions, platform, settings (secrets redacted) and the last 1,000 log lines for bug reports.
- Health: the extension pings the core every 30 s while sessions are open. On a missed ping or process exit, mark all sessions as lost, restart the core, and offer to reconnect. Never hang the UI waiting for a dead process.

## 10. Roadmap: what to build first, what to defer

Build a walking skeleton first: the thinnest path from a keystroke in VS Code, through the Rust sidecar, to rows in a grid, on one engine and one platform. It proves the hardest integration (process, protocol, packaging) before you invest in features.

```mermaid
flowchart TB
    P0["<b>Phase 0 · Walking skeleton</b> (2–3 weeks, est.)<br/>Cargo workspace + extension; sidecar managed by vscode-languageclient<br/>SQLite only: connect, run a query, show the first 200 rows<br/>CI builds and smoke-tests a linux-x64 VSIX"]
    G0{{"Gate: a query round-trips from the editor to the grid and back"}}
    P1["<b>Phase 1 · MVP</b> (6–8 weeks, est.)<br/>PostgreSQL + MySQL, connection UI, SecretStorage, TLS<br/>Schema explorer, ResultStore with spill and cap, cancel, CSV/JSON export<br/>Virtual grid, query history, all seven platform VSIX builds"]
    G1{{"Gate: cancel and 1M-row tests pass on every platform; a handful of beta users daily"}}
    P2["<b>Phase 2 · Daily driver</b> (6–8 weeks, est.)<br/>SSH tunnels, production tags, destructive-query confirm, read-only mode<br/>Schema-aware SQL completion over LSP, manual transaction mode<br/>Public release on the VS Code Marketplace and Open VSX"]
    G2{{"Gate: signed full release, clean installs, and 30 days on both registries with zero open data-loss or credential-leak bugs"}}
    P3["<b>Phase 3 · GUI workspace & visual operations</b> (8–10 weeks, est.)<br/>Shared multi-entry React webview kit, GUI Connection Editor + groups<br/>Dedicated Table Data View (filter, sort, inspector) & safe inline PK editing<br/>Visual Table Designer + DDL preview, GUI export/import/backup & history"]
    G3{{"Gate: GUI flows replace multi-step native dialogs; Playwright + real-DB DML/DDL/backup suites pass; zero secret leaks in webview state"}}
    P4["<b>Phase 4 · Deferred (v3+)</b> · only when users ask for it<br/>ER diagram viewer, mock data generator, EXPLAIN plan viewer<br/>Server-side cursors, ~/.ssh/config, credential providers, MessagePack pages<br/>SQL Server via tiberius and other engines after driver conformance"]

    P0 --> G0 --> P1 --> G1 --> P2 --> G2 --> P3 --> G3 -.-> P4
```

Each gate is a test you can run, not a feeling. Durations are rough estimates for one developer working part-time; MVP and Phase 3's GUI workspace are where most of the product engineering happens.

See the [Phase 2 exit gate](development-plan.md#phase-2-exit-gate) for release
status and the remaining verification steps.

### GUI workspace and visual operations (Phase 3)

`database-client.com` demonstrates why developers prefer GUI-first workflows inside VS Code over chaining modal `QuickPick` and `InputBox` prompts: a single connection screen with URI paste and live testing, editor-tab table views with instant filtering and inline edits, and a visual table designer that previews dialect DDL before running it. Quarry adopts those high-value workflows in Phase 3 while rejecting scope sprawl that would dilute reliability:

| Capability in `database-client.com` | Quarry Phase 3 stance | Architectural boundary |
| --- | --- | --- |
| Visual Connection Form (tabs, URI paste, SSL/SSH, Test Connection) + Explorer groups/search | **Adopt (Milestone 3.1)** | `WebviewPanel` form + host-mediated pickers + `db/testConnection`; secrets never echoed to webview or `vscode.setState` |
| Dedicated Table Data View (multi-tab, filter/sort, cell inspector) | **Adopt (Milestone 3.2)** | Editor-area `WebviewPanel` reusing Glide Data Grid + `ResultStore`; filter/sort SQL built in Rust (`db/browseTable`) |
| Inline cell editing, add/clone/delete rows | **Adopt (Milestone 3.3)** | PK-keyed parameterized DML planned & applied transactionally in Rust (`db/planTableEdits`, `db/applyTableEdits`) with mandatory SQL preview |
| Visual Table Designer, View DDL, GUI create/alter/drop/truncate | **Adopt (Milestone 3.4)** | Catalog introspection (`db/describeTable`) + Rust dialect DDL planner (`db/planTableDdl`); honors `readOnly` and `confirmDestructive` |
| GUI Export/Import/Backup wizards & Query History/Saved Queries | **Adopt (Milestone 3.5)** | Rust-streamed `db/export` & `db/importData`, plus `JobManager` backup/restore (`db/startBackup`, `db/startRestore`, `db/jobEvent`) |
| ER Diagrams & Mock Data Generator | **Defer to Phase 4 (v3+)** | Useful visual tools, but lower daily urgency than connection, browsing, editing, and DDL workflows |
| 40+ engines (NoSQL, Kafka, RabbitMQ, Docker, SFTP/SSH terminal) | **Out of scope** | Keep Quarry focused on relational engines passing the shared Rust conformance suite |

### Database backup and restore

Integrated into Phase 3 (Milestone 3.5) behind the GUI Backup/Restore panel and
async job runtime, on-demand backups cover local recovery and logical dumps for
refreshing development or staging databases. The unit is one database, including
its schema and data. `db/export` takes a `resultId` and writes the rows retained
for that query. Backup jobs use the database engine directly, so query row caps
and result eviction have no effect on the artifact.

| Approach | Benefits | Costs and limitations |
| --- | --- | --- |
| Document the engine tools | Gives users a path now with little Quarry maintenance | Users manage client installation, connection settings, files, and errors outside VS Code |
| Use each engine's backup API or tools | Keeps engine-specific snapshot and restore behavior and produces artifacts users can use outside Quarry | Adds cancellation, disk and lock handling, and per-engine compatibility testing. Server tools also add executable discovery, version checks, and credential handling |
| Generate a shared dump format in Rust | Gives Quarry control over the format and avoids external client binaries | Quarry would own snapshot consistency, object dependencies, type fidelity, and compatible restores across engines. Each engine version expands the test and support burden |

Start with the SQLite Online Backup API (enabling `rusqlite`'s `backup`
feature). Quarry already bundles SQLite, and the result is a database file users
can reopen directly. Run each backup on a dedicated OS thread—outside session
actors and Tokio's shared `spawn_blocking` pool—using a dedicated read-only
source connection. To avoid 2–3× write amplification on the private staging
file, disable staging journaling and per-step fsyncs (`PRAGMA journal_mode =
OFF`, `PRAGMA synchronous = OFF`, `PRAGMA temp_store = MEMORY`) during the copy,
then issue a single `sync_all()` after closing the staging connection and
publish atomically without overwriting (`hard_link` + `remove_file`, since POSIX
`rename` overwrites and the workspace forbids `unsafe_code`). Pace incremental
batches (e.g., 256–512 pages per step with inter-step throttling) so the copy
does not saturate the host disk while giving Quarry points to report progress
and cancel. Writes from other connections can restart the copy inside SQLite.
Bound the observed restarts and the time without forward progress, then report
failure if the copy cannot finish. `VACUUM INTO` remains a future opt-in fallback
for write-heavy WAL databases. It takes one read snapshot and compacts the
output, while holding a WAL read mark and providing no page-level progress or pacing.
[SQLite Online Backup API](https://www.sqlite.org/backup.html)

If demand justifies server support, wrap PostgreSQL's `pg_dump` and `pg_restore`
first, then assess MySQL and MariaDB separately. A PostgreSQL archive covers one
database. Cluster-wide roles and tablespaces and any required extensions must be
provisioned as appropriate on the target. Default to custom archive format
(`-Fc`) with fast streaming compression (`--compress=zstd:1` or `lz4` when
supported by the installed tool, falling back to default zlib) and
single-threaded execution (`-j 1`) so workspace-host disk writes stay compact
and target server WAL/IOPS spikes stay bounded; defer parallel directory dumps
(`-Fd -j N`) to an explicit opt-in later. Tool and server versions constrain
compatibility, and restore can execute code from the source database. Scope the
first server restore to a trusted archive and a fresh non-production database.
[PostgreSQL dump](https://www.postgresql.org/docs/current/app-pgdump.html) · [PostgreSQL restore](https://www.postgresql.org/docs/current/app-pgrestore.html)

Run backup and restore as asynchronous background jobs (`db/startBackup`,
`db/startRestore`, `db/cancelJob`, and throttled `db/jobEvent` notifications)
rather than `db/export`'s single-request RPC model, so VS Code, active queries,
health pings, and LSP completions stay responsive. Async execution solves
responsiveness, not physical disk saturation: enforce a low concurrency cap
(at most 1 active job per profile and 2 globally), preflight destination free
space before starting, and warn users before running client-driven dumps on
large databases (multi-GB) where server-side or continuous tools (`pgBackRest`,
cloud snapshots, `litestream`) are the right fit. Defer OS copy-on-write
snapshots (APFS/Btrfs reflinks) as non-portable over-engineering.

The extension chooses and confirms the source and destination. The Rust sidecar
owns the job on the workspace host and reports its status. Backup files and
restore inputs stay on that host during the job and carry sensitive data.
Never pass database secrets in child-process argument lists or environment
variables: for `pg_dump` and `pg_restore`, write credentials to an ephemeral
`0600` file, pass only its path via `PGPASSFILE`, and remove the file on job
exit (plus sweep stale files on sidecar startup). When routing server tools
through `dbcore-tunnel`, pass `host=<real-host> hostaddr=127.0.0.1
port=<tunnel-port>` so `sslmode=verify-full` still verifies SNI and the server
certificate hostname. Both credentials and dump contents stay out of logs and
diagnostic bundles. See the
[phased implementation and acceptance checks](development-plan.md#database-backup-and-restore).

## 11. Risks and open questions

The biggest risk is not technical: it's scope. Database clients grow without end (ER diagrams, data editing, diffing, ten engines). Hold the line on three engines and a great grid until the core is solid.

| Risk | Likelihood | Impact | Mitigation |
| --- | --- | --- | --- |
| Scope creep: chasing 40+ engines or infra tools (Docker/SFTP/NoSQL) before relational workflows are great | High | High | Phase gates (section 10); adopt GUI ergonomics without engine sprawl; every new engine must pass the conformance suite |
| Cancel doesn't actually stop server-side work on some engine | Medium | High | Dedicated `CancelHandle` per engine; integration test that checks server activity, not just the client future |
| Cross-platform build breakage (glibc, musl, arm64) | Medium | Medium | `rustls` only, `zigbuild`/`cross`, a smoke test per VSIX in CI |
| Grid performance on wide tables (200+ columns) or huge cells | Medium | Medium | Canvas grid, column virtualization, 64 KB cell truncation |
| Sidecar blocked by antivirus or corporate policy on Windows | Low–Medium | High | Code-sign the Windows binary; document the binary path for allow-listing |
| SQL splitter mis-splits vendor syntax and runs half a statement | Medium | High | Lexer-based splitter + fuzzing; "run selection" always sends exactly what is selected |
| Credential leak through logs, webview state, or crash reports | Low | Very high | `secrecy` types, redaction tests, no SQL in logs by default, never echo saved secrets to webviews or `vscode.setState` |
| SQL injection or data corruption from inline grid edits or Table Designer | Medium | Very high | Build parameterized DML and dialect DDL strictly in Rust, require PK identity and SQL preview, apply in one transaction with rollback, enforce `readOnly` at DB level |
| Multi-tab Table Data Views exhausting sidecar memory or leaking `resultId`s | Medium | Medium | Enforce global `ResultStore` LRU + memory cap, dispose `resultId` on tab close, keep `retainContextWhenHidden: false` |

### Open questions

- Do you need SQL Server and Oracle? SQL Server (`tiberius`) is feasible in pure Rust for Phase 4. Oracle needs Oracle's client library (ODPI-C), which breaks the "one static binary" model. Decide before promising it.
- macOS: confirm whether binaries extracted from a VSIX need signing and notarization to avoid Gatekeeper prompts. Complete the clean-machine checks before the signed full release.
- Inline grid editing on tables without an explicit primary key (e.g., SQLite `rowid`, Postgres `ctid`, or read-only fallback): Phase 3 starts strictly with explicit primary keys; decide later whether opt-in `rowid`/full-row matching is safe enough to expose.
- ER diagram and mock data priority in Phase 4: validate post-Phase-3 user demand before adding a graph layout engine or synthetic data generator to the webview bundle.
- Should the core also power a standalone CLI or a Tauri desktop app? Keep `dbcore-engine` free of any LSP types so that option stays open.
- Business model: open source (Apache-2.0) is locked in `LICENSE`; keep `cargo deny` enforcing dependency license compatibility.
