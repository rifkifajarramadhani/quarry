# Quarry phased development plan

This plan translates the [Quarry blueprint](rust-vscode-db-client-blueprint.md) and [engineering guidelines](../AGENTS.md) into an ordered, milestone-driven build sequence. Every phase ends in an executable verification gate rather than a subjective sign-off.

## Goals, constraints, and sequencing strategy

Quarry is a thin TypeScript VS Code extension paired with a Rust sidecar binary (`dbcored`) over LSP-framed JSON-RPC (stdio). The goal of this sequencing is to **de-risk the hardest architectural boundaries first**—process lifecycle, typed Rust-to-TypeScript protocol, paging, and VSIX packaging—on one local engine (SQLite) and one platform (`linux-x64`) before multiplying complexity across three database engines and seven build targets.

### Core constraints

| Constraint | Target | Why it shapes the plan |
| --- | --- | --- |
| Activation & sidecar startup | Extension `< 50 ms`; `initialize < 50 ms` | Sidecar spawns lazily; no eager connections or warmups on startup |
| First rows on screen | `< 200 ms` after server returns them | Command-plus-pull protocol (`db/execute` -> `db/queryEvent` -> `db/fetchRows`) |
| Large result memory | Bounded on 1M–10M rows | Chunked `ResultStore` with disk spill, hard row cap, and async backpressure |
| Crash & hang isolation | Never hangs VS Code; zero auto-replay | Separate process, `panic = "unwind"` per session, 30 s health ping, explicit reconnect |
| Remote environments | Remote-SSH, WSL, Dev Containers, Codespaces | `extensionKind: ["workspace"]`; credentials stay in VS Code `SecretStorage` |
| Distribution | 7 platform VSIX packages, offline-ready | `rustls` everywhere (no OpenSSL), prebuilt `dbcored` per VSIX, smoke-tested in CI |
| Team & timeline assumptions | 1 developer part-time (or small team) | Strict phase gates to prevent scope creep (extra engines, data editing, ER diagrams) |

### Phase flow and gates

```mermaid
flowchart TB
    P0["<b>Phase 0 · Walking skeleton</b> (2–3 weeks, est.)<br/>Workspace scaffold, domain ports, SQLite driver<br/>LSP + db/* protocol + TS typegen, thin extension + basic grid<br/>CI + linux-x64 VSIX smoke test"]
    G0{{"Gate 0: SQLite query round-trips editor -> dbcored -> grid in packaged linux-x64 VSIX"}}
    P1["<b>Phase 1 · MVP</b> (6–8 weeks, est.)<br/>ResultStore spill/cap/LRU, dialect SQL splitter<br/>Postgres + MySQL drivers + conformance suite, TLS<br/>SecretStorage, schema explorer, Glide virtual grid, export, history, 7-target VSIX"]
    G1{{"Gate 1: Server-side cancel + 1M-row RSS tests pass; 7 VSIX smoke tests green; daily beta"}}
    P2["<b>Phase 2 · Daily driver & release</b> (6–8 weeks, est.)<br/>In-process SSH tunnels (russh + TOFU), prod safety rails & read-only<br/>Manual transaction mode, schema-aware LSP SQL completion<br/>Diagnostics bundle, signing/notarization, Marketplace & Open VSX"]
    G2{{"Gate 2: Signed full release, clean installs, and 30 days on both registries with zero open data-loss or credential-leak bugs"}}
    P3["<b>Phase 3 · Deferred backlog (v2+)</b><br/>Database backup and restore, grid data editing, SQL Server, EXPLAIN viewer<br/>Server-side cursors, ~/.ssh/config, credential providers, MessagePack"]

    P0 --> G0 --> P1 --> G1 --> P2 --> G2 -.-> P3
```

## Non-negotiable architectural invariants

Enforce these rules from the first commit so later phases never require a rewrite:

1. **Crate dependency direction:** `dbcored -> dbcore-engine -> dbcore-domain`, and `dbcore-driver-* -> dbcore-domain`. `dbcore-domain` stays free of I/O, Tokio, drivers, and transport types. `dbcore-engine` never imports driver crates or LSP types (preserving future CLI/Tauri reuse).
2. **Stdio protocol cleanliness:** `stdout` is strictly reserved for LSP `Content-Length` JSON-RPC frames; all `tracing` logs emit JSON lines to `stderr`. Guard this with an automated lint/test forbidding `println!` in `dbcored`.
3. **Single-owner connection actors:** Each session runs as a Tokio task owning its `Box<dyn DbConnection>` behind an `mpsc` channel (no `Mutex` around connections). Schema browsing always uses a separate metadata connection per profile.
4. **Real engine-level cancellation:** Acquire `Arc<dyn CancelHandle>` before executing a statement; never rely on dropping a future to stop server-side work. `db/cancel` must be idempotent.
5. **Single source of truth for wire types:** `dbcore-protocol` owns DTOs and generates TypeScript definitions. CI fails if freshly generated types differ from tracked files. Integers beyond JavaScript's safe range (`> 2^53`) and decimals travel as strings.
6. **Zero-trust security boundaries:** Secrets live only in VS Code `SecretStorage`, cross stdio only per connect, and are wrapped in `secrecy::SecretString` in Rust (never in CLI args, env vars, logs, or diagnostics). Webview messages are validated at the extension boundary, CSP uses a nonce, `localResourceRoots` is restricted to bundled assets, and database values render strictly as text.
7. **Verbatim user SQL:** Never rewrite user SQL silently (e.g., injecting `LIMIT`). Send an editor selection verbatim.

---

## Phase 0: Walking skeleton (2–3 weeks, est.)

**Objective:** Prove the full integration spine—VS Code editor -> `CoreClient` -> `dbcored` (SQLite) -> paged rows -> results webview—packaged as a working `linux-x64` VSIX.

### Milestone 0.1: Workspace scaffold, toolchains, and CI baseline

Set up the polyglot repository structure, strict formatting/linting, and automated checks before writing application logic.

- [x] Initialize Cargo workspace (`Cargo.toml`, `rust-toolchain.toml`, `deny.toml`) with crate skeletons: `crates/dbcore-domain`, `crates/dbcore-engine`, `crates/dbcore-sql`, `crates/dbcore-driver-sqlite`, `crates/dbcore-protocol`, and `crates/dbcored`
- [x] Configure Cargo release profile (`lto = "thin"`, `codegen-units = 1`, `strip = true`, `opt-level = 3`, `panic = "unwind"`) and driver feature flags (`sqlite` enabled by default for Phase 0)
- [x] Initialize `extension/` and `extension/webview-grid/` with a pinned package manager + lockfile, strict `tsconfig.json`, and checked-in Biome configuration (`check`, `typecheck`, `test`, `build` scripts)
- [x] Add `.gitignore` keeping credentials, local DBs, exports, spill files, logs, and build artifacts out of Git
- [x] Add GitHub Actions PR workflow running `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`, `cargo test --locked --workspace --all-features`, `cargo deny check`, and TS `check` / `typecheck` / `test`

### Milestone 0.2: Domain ports and SQLite driver

Establish the clean domain boundary and validate the driver trait against the simplest local engine.

- [x] Define core entities and value model in `dbcore-domain`: `Value` (including `Decimal(String)`, `Bytes`, temporal types via the `time` crate (`chrono` is flagged unmaintained by RUSTSEC-2026-0543), `Array`, and `Other { type_name, text }`), `ColumnMeta`, `Row`, `Statement`, `ExecSummary`, `SchemaNode`, `Capabilities`, `ConnectConfig`, and `secrecy::SecretString` wrapper with debug-redaction unit test
- [x] Define typed `DbError` with stable error code enum (`AUTH_FAILED`, `NETWORK`, `TLS`, `TIMEOUT`, `SQL_ERROR`, `CANCELLED`, `SESSION_LOST`, `INTERNAL`) and optional `sqlstate` / `position`
- [x] Define async port traits in `dbcore-domain`: `Driver`, `DbConnection`, `CancelHandle`, `RowSink` (`columns`, `row` returning `Result<(), SinkError>`)
- [x] Implement `dbcore-driver-sqlite` using `rusqlite` on `tokio::task::spawn_blocking` (never blocking Tokio worker threads), wiring `InterruptHandle` into `CancelHandle`, implementing `execute`, `ping`, and basic `sqlite_master` introspection
- [x] Add unit and integration tests for SQLite type mapping, error code mapping, and `CancelHandle` interruption on a long-running query (e.g., recursive CTE)

### Milestone 0.3: Minimal engine and in-memory result buffer

Prove session ownership, panic containment, and command-plus-pull paging without yet building disk spill.

- [x] Implement `DriverRegistry` and `SessionManager` in `dbcore-engine` using one Tokio actor task per session (`mpsc` command channel, `Arc<dyn CancelHandle>` stored in `SessionHandle`)
- [x] Wrap each session actor task to catch panics (`panic = "unwind"`), marking only that session failed without crashing `dbcored`
- [x] Implement basic `QueryExecutor` returning `queryId` immediately and emitting throttled progress events (`<= 100 ms`)
- [x] Implement an in-memory `ResultStore` supporting chunked storage, `fetch_rows(result_id, offset, limit)`, and `dispose_result(result_id)` (designed behind internal chunk abstractions so Phase 1 adds disk spill without changing callers)
- [x] Add minimal `dbcore-sql` statement splitting for single-statement / cursor / verbatim-selection execution
- [x] Verify cancel, paging, and session panic isolation in `dbcore-engine` using an in-memory `FakeDriver`

### Milestone 0.4: Protocol DTOs, TypeScript codegen, and `dbcored` transport

Lock the wire contract and generate TypeScript types from Rust before building the extension UI.

- [x] Define Phase 0 wire DTOs in `dbcore-protocol`: `initialize` (with integer `protocolVersion`), `db/connect`, `db/disconnect`, `db/execute`, `db/queryEvent`, `db/fetchRows`, `db/cancel`, `db/disposeResult`, and JSON-RPC error payload (`data.code`)
- [x] Encode row pages as JSON arrays (`[[1, "a"], ...]`), preserving `i64` outside `±2^53` and `Decimal` as strings, and enforce `limit <= 2000` at the RPC boundary
- [x] Wire Rust-to-TS type generation (`ts-rs` or `specta`) writing tracked types into `extension/src/protocol/` and add a CI drift check + golden JSON serialization fixtures
- [x] Build `crates/dbcored` with `--stdio` (LSP `Content-Length` framing over stdin/stdout, JSON `tracing` spans to stderr) and a minimal `dbcored repl` mode for standalone debugging
- [x] Add a lint/test ensuring zero non-protocol output reaches `stdout` and verify `initialize` responds in `< 50 ms`

### Milestone 0.5: Thin VS Code extension and minimal results webview

Connect VS Code to `dbcored` with full lifecycle discipline and the thinnest usable UI.

- [x] Configure `extension/package.json` with `extensionKind: ["workspace"]`, lazy activation events, and starter settings (`dbclient.core.path`, `dbclient.core.logLevel`, `dbclient.results.pageSize`)
- [x] Implement `CoreClient` using `vscode-languageclient`: lazy spawn, `protocolVersion` check, stderr piped to `DB Client: Core` output channel, 30 s health ping while sessions exist, crash/exit detection -> invalidate sessions & results -> restart -> prompt reconnect (never auto-replay SQL), plus `Restart Core` command
- [x] Implement quick SQLite connect command (file picker), minimal editor-to-session binding (`document.uri -> profileId` in `workspaceState`), and `Run Statement / Selection` command (`Ctrl+Enter`)
- [x] Build `ResultsPanel` (`WebviewView`) with nonce CSP, restricted `localResourceRoots`, validated typed `postMessage` bridge (`webview -> extension -> db/fetchRows`), `--vscode-*` theme tokens, and a minimal results table rendering the first 200 rows as plain text (distinct `NULL`, duration, and row count)

### Milestone 0.6: Linux x64 VSIX packaging and smoke test

Prove packaging and end-to-end execution early rather than at the end of MVP.

- [x] Add build script bundling the release `dbcored` binary into `extension/` and producing `vsce package --target linux-x64`
- [x] Add CI job that builds the `linux-x64` VSIX, extracts/launches the packaged `dbcored`, verifies `initialize` succeeds within `< 50 ms`, and validates binary size baseline
- [x] Add `@vscode/test-electron` end-to-end smoke test: activate extension, open disposable SQLite DB, execute a `.sql` query from an editor, assert rows appear in the results panel, and verify clean recovery after killing `dbcored`

### Phase 0 exit gate

Phase 0 is complete only when all of the following pass on a clean CI run:

- Full Rust baseline (`cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`, `cargo test --locked --workspace --all-features`, `cargo deny check`)
- Full TypeScript baseline (`check`, `typecheck`, `test`, `build`) for both `extension/` and `extension/webview-grid/`
- Generated TypeScript types match `dbcore-protocol` with zero drift
- Packaged `linux-x64` VSIX passes binary `initialize` smoke test and end-to-end SQLite editor-to-grid test

### Phase 0 failure modes to watch

- **Stdout corruption:** Any dependency or `println!` writing to stdout breaks LSP framing. Enforce a CI test that runs `dbcored --stdio` and validates every stdout byte is a framed JSON-RPC message.
- **Blocking the Tokio runtime:** Calling `rusqlite` directly inside an `async fn` stalls `db/cancel` and health pings. Isolate every SQLite operation on `spawn_blocking`.
- **Leaking SQL parsing into TypeScript:** Even in Phase 0, resist parsing statements in TS beyond cursor offset / selection extraction; pass text + cursor/range to Rust.

---

## Phase 1: MVP (6–8 weeks, est.)

**Objective:** Deliver a reliable multi-engine database client (PostgreSQL, MySQL/MariaDB, SQLite) with bounded memory on millions of rows, real server-side cancellation, full schema browsing, canvas virtual grid, export, history, and all seven platform VSIX artifacts.

### Milestone 1.1: Bounded `ResultStore` with disk spill, caps, and backpressure

Harden data storage before connecting high-throughput network databases.

- [x] Upgrade `ResultStore` to 1,024-row chunks held in memory up to `dbclient.results.maxMemoryMB` (default 256 MB)
- [x] Spill overflow chunks to temp files under `globalStorageUri` (received during `initialize`) using a length-prefixed binary chunk encoding with an in-memory `chunk_no -> file offset` O(1) seek index (a small tag-plus-payload codec in `dbcore-engine` replaced `postcard`/`bincode`, so the domain `Value` needs no `serde`)
- [x] Enforce `dbclient.results.maxRows` (default 1,000,000): sink returns `Err(CapReached)`, driver stops reading and triggers `CancelHandle`, result is marked `truncated: true`
- [x] Preserve async backpressure in `RowSink::row` so slow disk spill slows DB reads instead of growing unbounded buffers
- [x] Implement global result LRU eviction (default 20 results), automatic cleanup of temp spill files on `disposeResult`, session disconnect, sidecar startup (stale temp cleanup), and graceful shutdown
- [x] Implement large-cell truncation (`> 64 KB`) and binary preview (`{ len, preview_hex }` for first 64 bytes) in page payloads, plus an on-demand `db/fetchCell` RPC for full cell inspection
- [x] Prove spill, cap, truncation, backpressure, and LRU eviction deterministically with `FakeDriver` unit tests

### Milestone 1.2: Dialect-aware SQL splitter (`dbcore-sql`) and multi-statement scripts

Make running whole files and complex scripts trustworthy across Postgres, MySQL, and SQLite.

- [x] Build a lexer-based, dialect-aware statement splitter in `dbcore-sql` handling single/double-quoted strings, escaped quotes, `--` and `/* ... */` (nested for Postgres) comments, Postgres `$$` / `$tag$` dollar quoting, MySQL `DELIMITER`, and T-SQL `GO`
- [x] Add `sqlparser-rs` best-effort statement classification (`SELECT`, `DML`, `DDL`, `TX`, `UNKNOWN`) that gracefully falls back to `UNKNOWN` on vendor syntax without ever blocking execution
- [x] Support cursor-to-statement resolution (`range` / cursor offset in `db/execute`) while preserving verbatim execution when a user selects text
- [x] Update `QueryExecutor` and `db/queryEvent` to execute multi-statement scripts sequentially, creating a distinct `resultId` per row-returning statement and emitting `statementDone`, server notices, affected row counts, and per-statement errors
- [x] Add `proptest` property tests and a `cargo-fuzz` target proving the splitter never panics and preserves exact byte spans across dialects

### Milestone 1.3: Driver conformance suite, PostgreSQL, and MySQL/MariaDB drivers

Build a shared contract test suite first so every driver proves identical reliability guarantees.

- [x] Create a shared driver conformance test suite using Rust `testcontainers` covering: all `Value` type families (exact `DECIMAL`, `BIGINT > 2^53`, `TIMESTAMPTZ`, `UUID`, `JSON`/`JSONB`, `BYTEA`/`BLOB`, arrays, custom/unknown `Other` types), error code mapping (`AUTH_FAILED`, `NETWORK`, `TLS`, `SQL_ERROR` with `sqlstate` + `position`), TLS modes, metadata introspection, server-side cancel, and 1M-row cap under RSS budget
  - The opt-in Testcontainers suite starts PostgreSQL, MySQL, and MariaDB locally. Run `cargo test --locked -p dbcore-conformance --test testcontainers -- --ignored`. The suite generates PostgreSQL TLS and mutual TLS certificates with OpenSSL. It also verifies MySQL’s generated CA and hostname rejection. The CI service jobs run the version-specific cases and observe cancellation through `db/cancel`.
- [x] Implement `crates/dbcore-driver-postgres` behind Cargo feature `postgres` using `tokio-postgres`, `rustls`, and `rustls-platform-verifier`:
  - [x] Extended protocol (`query_raw`) for typed columns + streaming, with simple-protocol text fallback for statements that cannot be prepared
  - [x] Side-channel cancellation via `tokio_postgres::CancelToken` on a separate socket
  - [x] TLS modes (`disable`, `prefer`, `require`, `verify-ca`, `verify-full`) plus custom CA, client cert, and client key files
  - [x] Server notices forwarding and catalog introspection (`pg_catalog` / `information_schema`)
- [x] Implement `crates/dbcore-driver-mysql` behind Cargo feature `mysql` using `mysql_async` and `rustls`:
  - [x] Track connection ID and implement `CancelHandle` via `KILL QUERY <id>` on a second connection
  - [x] TLS modes + custom CA / client certs
  - [x] Full type mapping (unsigned 64-bit integers, exact `DECIMAL`, `JSON`, `BLOB`, temporal types) and `information_schema` introspection
  - The live driver test uses a disposable server supplied through `QUARRY_MYSQL_PORT`, `QUARRY_MYSQL_USER`, `QUARRY_MYSQL_PASSWORD`, and `QUARRY_MYSQL_DATABASE`. Run `cargo test --locked -p dbcore-driver-mysql --test server -- --ignored` for each server.
  - MariaDB exposes its JSON alias as text. MySQL's native JSON type maps to JSON values. Editor statements use the binary protocol and are limited to statements the server can prepare.
- [x] Enforce default 15 s deadlines on `connect` and `introspect` (no default timeout on user queries)
- [x] Confirm the two Day-1 reliability assertions on hosted CI (verified green on `Driver conformance` across Postgres 13–17, MySQL 8.4, and MariaDB 11.4):
  1. Start `SELECT pg_sleep(60)`, call `db/cancel`, assert the query vanishes from `pg_stat_activity` within `2 s` (and equivalent `SELECT SLEEP(60)` check on MySQL)
  2. Run `SELECT generate_series(1, 5000000)` with `maxRows = 1_000_000`, assert process RSS stays under budget and `truncated == true`

### Milestone 1.4: Connections UI, `SecretStorage`, and schema explorer

Deliver the full VS Code navigation and execution UX.

- [x] Implement `ConnectionStore`: store non-secret profiles in `globalState`, passwords/passphrases/tokens in `SecretStorage` under `dbclient.secret.<profileId>`, default TLS to `verify-full` for remote hosts and `prefer` for localhost
- [x] Add connection create/edit/delete/test UI (QuickInput wizard or dedicated settings webview) with TLS state icons/warnings in the tree
- [x] Load one schema level through `db/introspect` on a **separate metadata connection** opened lazily for the profile’s live session. Use `$/cancelRequest` to cancel schema requests.
- [x] Implement `ConnectionsView` (`TreeDataProvider`): connections -> databases -> schemas -> tables/views -> columns, indexes, foreign keys
- [x] Implement `StatusBar` (active bound connection, running query spinner + elapsed timer, click-to-cancel), `CodeLensProvider` (`▶ Run` above each statement using `dbcore-sql` offsets), and editor binding quick-pick when running an unbound `.sql` file

### Milestone 1.5: Canvas virtual grid, export, and query history

Replace the Phase 0 minimal table with a production grid capable of smooth 1M-row scrolling.

- [x] Upgrade `extension/webview-grid/` to Glide Data Grid (canvas-based virtual grid with row and column virtualization)
- [x] Implement bounded webview LRU page cache (~20 pages), `vscode.setState` persistence (scroll position, column widths, active tab) with `retainContextWhenHidden: false`, and page refetch on reveal
- [x] Implement full type rendering rules: right-aligned numbers & exact decimals/bigints, ISO-8601 timestamps preserving server tz, dimmed `NULL` distinct from `""`, `<binary ...>` previews, truncated long cells (`> 64 KB`), and click-to-open detail/JSON inspector via `db/fetchCell`
- [x] Support multiple result-set tabs per execution plus a Messages tab (notices, affected counts, errors, timings) and truncated banner (`Showing first 1,000,000 rows`)
- [x] Implement Rust-side `db/export` (`csv`, `json`, `sql`) streaming directly from `ResultStore` to `targetPath` so rows never cross into JS, wired to a Save dialog in the results panel toolbar
- [x] Implement `HistoryStore` under `globalStorageUri` (SQLite or JSONL), recording timestamp, profile, duration, row count, and SQL per connection with QuickPick search and re-open in editor
- [x] Add Playwright test suite against a static grid harness with mocked pages covering 1M-row scroll, copy, column resize, large cells, and light/dark/high-contrast theme switching

### Milestone 1.6: Seven-platform VSIX matrix and remote verification

Scale packaging and CI to every target platform supported in v1.

- [x] Add GitHub Actions build matrix for all seven VSIX targets:
  - `linux-x64` (`x86_64-unknown-linux-gnu` on glibc 2.28)
  - `linux-arm64` (`aarch64-unknown-linux-gnu` on glibc 2.28)
  - `alpine-x64` (`x86_64-unknown-linux-musl` static with the musl linker)
  - `darwin-x64` & `darwin-arm64` (macOS runners)
  - `win32-x64` & `win32-arm64` (Windows runners)
- [x] Enforce a 20 MiB sidecar size budget and run an `initialize` smoke test on the binary extracted from each VSIX
- [x] Add service-container CI integration workflow covering Postgres 13–17, MySQL 8, MariaDB, and SQLite
- [x] Verify end-to-end behavior in WSL. On 2026-12-02, the packaged `linux-x64` VSIX from `f120308` passed the SQLite smoke suite in VS Code 1.148.0 on Windows 11 (build 26200.8037) with Ubuntu 26.04.1 under WSL 2.
  - Confirmed that the extension and bundled `dbcored` ran in Ubuntu. Verified editor queries, paging past 200 rows, selection and multi-statement execution, cancellation, history, and crash recovery without SQL replay. The extracted sidecar passed the startup and size budgets.
  - A disposable password-authenticated PostgreSQL connection worked after reloading the Windows workbench without re-entering the password. Its SecretStorage record was in the Windows profile, and the saved connection profile contained no plaintext password.
- [x] Verify end-to-end behavior in Remote-SSH and Dev Containers, including remote `dbcored` placement and UI-side `SecretStorage`. On 2026-12-02, the packaged `linux-x64` VSIX from `c6bff95` passed all five remote QA cases (`R01`–`R05`) plus desktop-local (`Show Local`) export rejection in VS Code 1.148.0 against Ubuntu 24.04 (Remote - SSH 0.128.0), Debian Bookworm (Dev Containers 0.481.0), and PostgreSQL 17.12. See [Phase 1 remote verification retest](tests/2026-12-02T12-45-30-0800/phase-1-remote-qa.md).

### Phase 1 exit gate

- Driver conformance suite passes for PostgreSQL, MySQL/MariaDB, and SQLite (including `pg_sleep` / `SLEEP` real cancel and 5M -> 1M row bounded-RSS test)
- Playwright 1M-row grid tests and `@vscode/test-electron` lifecycle tests pass
- All 7 platform VSIX packages build and pass startup smoke tests in CI
- Beta dogfooding by a small group of daily users completes with zero crash loops, leaked connections, or secret redaction failures

---

## Phase 2: Daily driver and public release (6–8 weeks, est.)

**Objective:** Add production safety rails, SSH tunneling, manual transactions, and schema-aware SQL completion, then publish Quarry to the VS Code Marketplace and Open VSX.

### Milestone 2.1: In-process SSH tunnels (`dbcore-tunnel`)

Support bastion-hosted databases natively across all OSes without relying on an external `ssh` binary.

- [x] Implement `crates/dbcore-tunnel` using `russh` (pure Rust, async) binding local forwards on `127.0.0.1:0` and routing driver TCP connections through the tunnel
- [x] Support password, private key (with passphrase stored in `SecretStorage`), and `ssh-agent` authentication
- [x] Implement strict `known_hosts` verification with interactive trust-on-first-use (TOFU) host key fingerprint confirmation in VS Code; never silently accept unknown or mismatched host keys
- [x] Tie tunnel lifecycle cleanly to both session and metadata connections, ensuring automatic teardown on disconnect/cancel and clean error reporting (`NETWORK` / `AUTH_FAILED`)
- [x] Add integration tests against a containerized OpenSSH server covering all auth modes, host key rejection, and tunnel drop recovery

### Milestone 2.2: Production safety rails and manual transaction mode

Protect users from accidental data loss on live databases.

- [x] Add environment tags (`dev` / `staging` / `production`) to connection profiles with distinct color badges in `ConnectionsView` and `StatusBar`
- [x] Extend `dbcore-sql` classification to flag destructive statements (`UPDATE` / `DELETE` without `WHERE`, `DROP`, `TRUNCATE`, `ALTER`) and enforce `dbclient.confirmDestructive` (`always` / `productionOnly` / `never`) with an explicit confirmation prompt before execution
- [x] Implement database-enforced read-only profile mode:
  - Postgres: `SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY`
  - MySQL/MariaDB: `SET SESSION TRANSACTION READ ONLY`
  - SQLite: open with `SQLITE_OPEN_READ_ONLY`
- [x] Add opt-in manual transaction mode per session with explicit `Commit` and `Rollback` actions in `StatusBar`, a persistent warning badge while a transaction is open, and disconnect confirmation if uncommitted work exists
- [x] Add integration tests proving read-only profiles reject writes at the database level (even if SQL classification cannot parse the statement)

### Milestone 2.3: Schema-aware SQL completion over LSP

Reuse the existing `vscode-languageclient` <-> `dbcored` LSP channel to make editing `.sql` files fast and accurate.

- [x] Cache per-profile schema metadata (tables, views, columns, types) inside `dbcored` with manual refresh and TTL invalidation
- [x] Implement LSP `textDocument/completion` in `dbcored` scoped to the active editor's bound profile: suggest schemas, tables/views after `FROM`/`JOIN`, columns for referenced tables/aliases, and dialect keywords
- [x] Add basic syntax/unbound-connection diagnostics and hover info (column types, nullability, FK target) over LSP
- [x] Verify completion latency stays snappy (`< 100 ms` from cache) and never blocks active query execution

### Milestone 2.4: Diagnostics, signing, and public release

Harden operational supportability and distribution trust before public launch.

- [x] Implement `DB Client: Collect Diagnostics` command bundling extension/core versions, platform, redacted settings, and the last 1,000 stderr log lines (with automated redaction tests proving no secrets or default SQL text leak)
- [x] Respect `vscode.env.isTelemetryEnabled` (if telemetry is added at all, emit only aggregate counts/durations—never SQL, schema names, or hostnames)
- [ ] Validate macOS binary signing & notarization on a clean macOS machine (confirming no Gatekeeper blocks on extracted VSIX binaries) and code-sign Windows binaries (plus document binary path for enterprise antivirus allow-listing)
- [x] Automate smoke tests and publication on release tags. The first Linux release publishes to the Marketplace and GitHub. Full releases publish all seven VSIX targets to both registries and GitHub.

Signing and publication are wired in [release.yml](../.github/workflows/release.yml). The [release runbook](release.md) records the setup and clean-machine checks required before the public release.

### Explorer and query workflow

- [x] Put Connections in a dedicated Quarry Activity Bar view and Results in the Panel. Offer the connection wizard and SQLite file picker when the tree is empty.
- [x] Open bound SQL editors from connection rows, preview up to 200 rows from a table or view, and run SQL from the editor toolbar.

### Phase 2 exit gate

- SSH tunnel, read-only enforcement, destructive confirmation, manual transaction, and LSP completion suites pass in CI
- Clean-machine install checks pass on Linux, macOS (Gatekeeper), and Windows (SmartScreen/Defender)
- Public Marketplace and Open VSX releases run for 30 days with zero open data-loss or credential-leak bugs

The Phase 2 feature work is in place. At `c5eeb6e`, the
[Quarry CI run](https://github.com/rifkifajarramadhani/quarry/actions/runs/47048336994)
passed all seven VSIX build and startup checks, including the packaged Linux
editor smoke test. The matching
[driver conformance run](https://github.com/rifkifajarramadhani/quarry/actions/runs/47048336812)
passed the database and OpenSSH suites. Clean-machine checks for a signed full
release are still pending.

[v0.1.1](https://github.com/rifkifajarramadhani/quarry/releases/tag/v0.1.1)
shipped for Linux on the Marketplace and GitHub on 2026-12-03. The 30-day
observation window starts when a full release is available on both registries.

1. Configure Apple signing and notarization and Windows signing. Confirm the
   Open VSX namespace and first-publication access. The
   [full release setup](release.md#configure-the-full-release) lists the inputs.
2. Build the next version on all seven targets. With publication awaiting
   approval, run the [clean install checks](release.md#verify-clean-installations)
   on the release artifacts and record the results.
3. Approve publication. Verify the version and target packages on the
   Marketplace, Open VSX, and GitHub. Record when the version became available
   on both registries and check incoming reports against the exit gate.

---

## Phase 3: Deferred backlog (v2+)

Do not start any item below until Phase 2's exit gate is met and user demand justifies the maintenance cost.
If demand for backups is confirmed, start with a file-backed SQLite snapshot
that can be reopened as a new database. See the
[first increment](#first-increment-async-job-runtime-and-sqlite-backup-to-a-new-file).

| Candidate feature | Trigger to build | Prerequisites / guardrails |
| --- | --- | --- |
| Database backup and restore | Repeated requests to snapshot SQLite databases or refresh development databases | Start with SQLite snapshots to new files. Validate server tool integration separately |
| Inline grid data editing (`UPDATE`/`INSERT`/`DELETE` by PK) | Top user demand post-v1 | Requires PK detection, generated DML preview, explicit transaction apply, and read-only lock checks; keep wire DTOs additive |
| SQL Server driver (`tiberius`) | Enterprise demand | Pure Rust; must pass the full driver conformance suite before shipping |
| `EXPLAIN` / execution plan viewer | Performance-focused users | Engine-specific JSON plan parsing + webview visualizer |
| Server-side cursor mode | Users exploring massive tables without full drain | Opt-in per query; clear UI warning for open transactions/locks |
| Pluggable `CredentialProvider`s | Cloud / ops users | `.pgpass`, `~/.my.cnf`, AWS IAM / GCP / Azure token auth |
| Advanced SSH (`~/.ssh/config`, `ProxyJump`, jump chains) | Multi-hop bastion users | Keep `known_hosts` pinning strict across every hop |
| MessagePack row pages | Profiling proves JSON paging is a bottleneck | Negotiate via `initialize` capabilities; keep JSON fallback |
| Standalone CLI or Tauri desktop app | Multi-surface reuse | Enabled by keeping `dbcore-engine` free of LSP types from Phase 0 |
| Oracle driver (`ODPI-C`) | Only if strategic | Breaks single static binary model; requires explicit packaging strategy |

### Database backup and restore

The [blueprint trade-offs](rust-vscode-db-client-blueprint.md#database-backup-and-restore)
favor engine-native formats executed as asynchronous background jobs with
explicit disk I/O controls. Scope these milestones to user-initiated operations
on a single local, development, or staging database; warn on large databases
(multi-GB) where server-side or continuous backup tools (`pgBackRest`, cloud
snapshots, `litestream`) belong instead. Treat scheduled backups, retention,
point-in-time recovery, OS copy-on-write snapshots, and cross-engine migration
as separate product decisions.

#### First increment: Async job runtime and SQLite backup to a new file

- [ ] Add `db/startBackup`, `db/cancelJob`, and `db/jobEvent` to the protocol.
  Send progress at most once every 200 ms per job and send terminal events
  immediately. A `JobManager` in `dbcored` caps concurrency at one active job
  per profile and two globally. Run backup work outside session actors and
  Tokio's shared `spawn_blocking` pool so queries, completions, and health
  pings stay responsive.
- [ ] Add a backup command for the main database of a file-backed SQLite profile
  wired to a cancellable VS Code progress notification. Enable `rusqlite`'s
  `backup` feature, preflight free disk space on the destination mount (and warn
  on large source files), and run SQLite's Online Backup API on a dedicated
  named OS thread using a dedicated read-only source connection.
- [ ] Minimize staging disk I/O by opening the private temporary destination
  next to the target path with `PRAGMA journal_mode = OFF`, `PRAGMA synchronous
  = OFF`, and `PRAGMA temp_store = MEMORY`, pacing `backup_step` in bounded
  batches (e.g., 256–512 pages with inter-step throttling), and enforcing a
  tight restart cap (e.g., max 3 restarts under concurrent writes). After
  closing the staging connection, call `sync_all()` once and publish atomically
  without overwriting (`hard_link` + `remove_file`, avoiding POSIX `rename`
  clobber and `unsafe` code). Handle locks, disk errors, cancellation, and stale
  temporary files after a sidecar crash. Also bound the time spent retrying
  without progress because SQLite can restart the copy internally. Treat the
  successful publication step as the point after which cancellation cannot undo
  the backup. Reopen the snapshot directly or recover a working copy to another
  new file with the same backup operation.
- [ ] Prove the round trip with a disposable WAL-mode database under concurrent
  writes. Reopen the result, check integrity, and compare schema objects and data
  against a known committed state. Exercise cancellation, restart-cap abort,
  low-space/write failure, a destination collision, and a filesystem that
  rejects the no-overwrite publication operation. Verify that a failed job
  preserves the source and any existing destination and leaves no partial file
  at the chosen path. Verify that concurrent queries stay responsive. Run the
  backup and reopen flow through a packaged extension in a remote workspace.

#### Follow-up: PostgreSQL logical dump and restore

- [ ] Confirm demand and validate a compatible `pg_dump` and `pg_restore` pair
  installed on the workspace host. Define supported server and archive versions
  before exposing the commands. Verify that tool authentication honors saved TLS
  and SSH settings: pass passwords exclusively via an ephemeral `0600`
  `PGPASSFILE` (passing only the path in the environment, cleaned up via RAII
  and startup sweep—never CLI args or `PGPASSWORD`), and pass `host=<real-host>
  hostaddr=127.0.0.1 port=<tunnel-port>` when routing through `dbcore-tunnel` so
  `sslmode=verify-full` preserves SNI and hostname checks. Reject unsupported
  configurations with an actionable error.
- [ ] Run `pg_dump` and `pg_restore` asynchronously via `tokio::process::Command`
  (`kill_on_drop(true)`, `application_name` tagging) under `JobManager`
  concurrency limits and preflight space/size checks. Default dumps to custom
  format (`-Fc`) with fast streaming compression (`--compress=zstd:1` or `lz4`
  when supported, falling back to default zlib) and `-j 1` to keep workspace
  disk writes and target server WAL/IOPS spikes bounded. Publish the archive
  atomically only after a successful dump. Restore trusted archives into
  explicitly confirmed fresh databases on writable non-production profiles.
  Transfer archive bytes directly between the tool and disk, bound stderr
  progress/diagnostic output, stop and reap the child process on cancellation,
  surface partial restore state when rollback is unavailable, and require an
  explicit retry.
- [ ] Run a disposable PostgreSQL round trip covering schema, rows, constraints,
  sequence state, and binary data. Cover `verify-full` over an SSH tunnel,
  `PGPASSFILE` cleanup and credential redaction, version mismatch, cancellation
  and process reaping, permission errors, and a restore that fails after work
  starts. Verify file selection and tool discovery in a remote workspace.
- [ ] Evaluate MySQL and MariaDB separately when demand warrants it. Establish
  supported tool and server versions, consistency guarantees, and restore tests
  for each before making a support commitment.

---

## Decisions to lock and their deadlines

Several open questions from the blueprint do not need answers today, while a few must be locked before Phase 0 begins so they do not create churn.

| Decision | Options | Recommendation | Decide by |
| --- | --- | --- | --- |
| Distribution license | Apache-2.0 | See [LICENSE](../LICENSE). Check dependency licenses with `cargo deny check` | Decided |
| TS type generator | `ts-rs` vs `specta` | `ts-rs` (mature, minimal macro footprint, easy deterministic file emission in CI) | Before Milestone 0.4 |
| Webview UI framework | React vs Svelte | React (first-class integration with Glide Data Grid, which is React-based) | Before Milestone 0.5 |
| Node package manager | `pnpm` vs `npm` | `pnpm` with pinned `packageManager` field (fast, strict workspace isolation) | Before Milestone 0.1 |
| Grid editing protocol hooks | Defer completely vs reserve capability flags now | Reserve `Capabilities.editable` and `ColumnMeta.isPrimaryKey` as optional fields in Phase 1 | Before Milestone 1.3 |
| macOS notarization & Windows signing | Defer to release week vs test early | Test VSIX-extracted binary execution on clean macOS/Windows during Milestone 1.6 | Before Phase 2 |
| Oracle / SQL Server commitment | Promise in v1 vs defer | Commit to Postgres/MySQL/SQLite for v1; SQL Server (`tiberius`) in v2; do not promise Oracle | Now (locked) |

---

## Verification matrix by phase

All commands align with the [engineering guidelines](../AGENTS.md#verification).

| Verification layer | Phase 0 | Phase 1 | Phase 2 |
| --- | --- | --- | --- |
| Rust format, Clippy (`-D warnings`), `cargo deny` | Required on every PR | Required on every PR | Required on every PR |
| Domain & `dbcore-sql` unit + property + fuzz tests | Unit tests | Unit + `proptest` + `cargo-fuzz` | + destructive-SQL classifier tests |
| Engine tests with `FakeDriver` | Cancel, paging, panic isolation | + spill, cap, backpressure, LRU | + manual tx, read-only guards |
| Driver integration (`testcontainers`) | SQLite (in-process) | Postgres 13–17, MySQL 8, MariaDB, SQLite | + OpenSSH container tunnel tests |
| Protocol golden JSON + TS typegen drift check | Required on every PR | Required on every PR | Required on every PR |
| Secret redaction & stdout purity checks | Required on every PR | Required on every PR | + diagnostics bundle redaction test |
| Extension E2E (`@vscode/test-electron`) | SQLite query + sidecar crash/restart | + explorer, export, cancel, history | + TOFU prompt, prod confirm, LSP completion |
| Grid UI (Playwright against mocked pages) | Basic smoke | 1M-row scroll, copy, resize, themes | Regression suite |
| VSIX build + binary `initialize` smoke test | `linux-x64` | All 7 targets + size budget | All 7 targets + signing/Gatekeeper check |
