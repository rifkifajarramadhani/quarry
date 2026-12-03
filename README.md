<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/brand/quarry-lockup-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="assets/brand/quarry-lockup-light.svg" />
  <img alt="Quarry" src="assets/brand/quarry-lockup-light.svg" height="48" />
</picture>

Quarry is a fast, crash-isolated database client for VS Code built from a thin TypeScript extension and a Rust sidecar binary (`dbcored`). It currently supports **SQLite**, **PostgreSQL**, and **MySQL / MariaDB** with bounded memory on million-row result sets, true server-side query cancellation, schema browsing on a dedicated metadata connection, and a canvas-based virtual result grid.

## Why Quarry exists

VS Code extensions must run their entry point in JavaScript/TypeScript inside a shared extension host, which creates recurring failure modes for database clients:

- **Large results exhaust memory and freeze the UI:** buffering hundreds of thousands of rows in the extension host or rendering DOM-per-cell tables degrades or crashes the editor.
- **Weak query cancellation:** simply dropping a client-side promise leaves heavy queries running on the database server.
- **High blast radius:** a native addon crash inside the extension host takes down every installed VS Code extension at once.
- **Tight UI coupling:** embedding connection management, SQL splitting, and result storage in VS Code-specific TypeScript prevents reusing the core in a CLI or desktop client.

Quarry addresses these constraints by moving all database work into a standalone Rust process (`dbcored`) that speaks LSP-framed JSON-RPC 2.0 over `stdio`:

- **Predictable memory at scale:** results drain into a chunked Rust `ResultStore` (1,024 rows/chunk) that holds chunks in memory up to a configurable budget (`256 MB` default), spills overflow chunks to temporary files with an O(1) seek index, applies async backpressure to the driver, and enforces a hard row cap (`1,000,000` rows default).
- **Real concurrency and true cancellation:** each database session runs as a single-owner Tokio actor behind an `mpsc` channel, with a separate metadata connection for schema exploration so browsing never blocks behind a long-running query. Cancellation uses each engine's native side channel (`tokio_postgres::CancelToken`, MySQL `KILL QUERY <id>`, SQLite `InterruptHandle`) via an explicit `CancelHandle`.
- **Crash isolation and remote support:** running `dbcored` out-of-process isolates failures from VS Code, avoids opening local TCP ports (no port conflicts or local HTTP attack surface), and runs on the workspace side (`extensionKind: ["workspace"]`) for Remote-SSH, WSL, Dev Containers, and Codespaces while keeping credentials on the UI side in VS Code `SecretStorage`.
- **Full database type fidelity:** native Rust drivers (`tokio-postgres`, `mysql_async`, `rusqlite`) sit behind a Clean Architecture domain port (`dbcore-domain`) instead of a lowest-common-denominator wrapper, preserving exact decimals, integers outside JavaScript's safe integer range (`> 2^53`), server notices, and unknown/extension types (`CellValue::Other`).
- **Reusable core:** `dbcore-domain` and `dbcore-engine` have no VS Code or LSP dependencies, keeping the core reusable for a standalone CLI, desktop app, or other IDE integrations.

### Key architectural trade-offs

| Decision | Choice | Why |
| --- | --- | --- |
| Rust integration model | Sidecar over `stdio` (LSP framing + `db/*` methods) | Crash isolation, full Tokio/native drivers, remote support, and `vscode-languageclient` lifecycle/tracing—without `napi-rs` host-crash risk, WASM socket limitations, or local TCP port exposure |
| Database drivers | Native drivers behind `dbcore-domain` traits | Arbitrary user SQL needs raw type info, server notices, multi-statement handling, and real side-channel cancellation that compile-time query libraries hide |
| Large result strategy | Drain into spillable `ResultStore` + paged pull (`db/fetchRows`) | Frees the database connection quickly without holding open server-side transactions/locks or silently rewriting user SQL with `LIMIT` |
| TLS stack | `rustls` (`ring`) + `rustls-platform-verifier` | Uses OS trust stores (including corporate CAs) while avoiding OpenSSL cross-compilation and `libssl` runtime incompatibilities across 7 VSIX targets |

## Architecture overview

```mermaid
flowchart TB
    subgraph VSC["VS Code window · extension host (TypeScript)"]
        WV["Results webview<br/>Glide Data Grid, LRU page cache"]
        UI["Explorer, CodeLens, StatusBar<br/>commands & query history"]
        SEC["SecretStorage<br/>OS keychain"]
        CC["CoreClient<br/>lazy spawn, restart, health ping"]
    end

    subgraph CORE["dbcored · Rust sidecar process (Tokio)"]
        TR["Transport<br/>LSP Content-Length JSON-RPC"]
        SQL["dbcore-sql<br/>dialect lexer splitter & classifier"]
        SM["SessionManager<br/>one actor per session + metadata conn"]
        RS["ResultStore<br/>in-memory chunks, disk spill, LRU, cap"]
        PG["PostgreSQL<br/>tokio-postgres"]
        MY["MySQL / MariaDB<br/>mysql_async"]
        SL["SQLite<br/>rusqlite (spawn_blocking)"]
    end

    PGDB[("PostgreSQL")]
    MYDB[("MySQL / MariaDB")]
    SLDB[("SQLite file")]

    WV <--> UI
    UI <--> CC
    SEC --> CC
    CC -- "JSON-RPC over stdio (LSP framing + db/*)" --> TR
    TR --> SQL
    TR --> SM
    SM --> RS
    SM --> PG & MY & SL
    PG -- "TCP + TLS (rustls)" --> PGDB
    MY -- "TCP + TLS (rustls)" --> MYDB
    SL -- "local file" --> SLDB
```

### Runtime and security contracts

- **Strict layer boundaries:** `dbcored -> dbcore-engine -> dbcore-domain`, and `dbcore-driver-* -> dbcore-domain`. `dbcore-domain` contains no I/O, Tokio, drivers, or transport types; `dbcore-engine` never imports driver crates or LSP types; workspace Rust lints forbid `unsafe` code and deny `print_stdout`.
- **Clean stdio transport:** `stdout` is strictly reserved for LSP-framed JSON-RPC messages; structured JSON `tracing` logs emit to `stderr` and pipe into VS Code's **DB Client: Core** output channel.
- **Command-plus-pull protocol:** `db/execute` returns a `queryId` immediately, progress arrives via throttled `db/queryEvent` notifications (`<= 100 ms`), and the webview pulls pages via `db/fetchRows` (enforcing `limit <= 2000` at the RPC boundary). Large cells (`> 64 KB`) and binary values are previewed in page payloads and loaded on demand via `db/fetchCell`. Exports (`db/export`) stream directly from Rust to disk so rows never cross into JavaScript.
- **Single source of truth for wire types:** `dbcore-protocol` owns all DTOs and generates TypeScript types into `extension/src/protocol/generated/` via `ts-rs`. CI fails on type drift or golden fixture mismatches.
- **Zero-trust credential handling:** passwords and passphrases stay in VS Code `SecretStorage`, cross `stdio` only when connecting, and are wrapped in `secrecy::SecretString` in Rust. Credentials, SQL text, and parameter values are never logged by default.
- **Safe failure recovery:** each session actor unwinds panics locally (`panic = "unwind"`) so one failing session cannot crash `dbcored`. If the sidecar exits or fails a 30-second health ping, the extension invalidates active sessions and results, restarts `dbcored`, and offers to reconnect—never replaying SQL automatically and never silently rewriting user SQL.
- **Hardened webview:** the results grid uses a nonce-based CSP, restricts `localResourceRoots` to bundled assets, validates all `postMessage` payloads at the extension boundary, renders database values strictly as text, and uses VS Code `--vscode-*` theme tokens.

## Repository layout

```text
quarry/
├─ Cargo.toml                     # Rust workspace, strict lints, release profile
├─ crates/
│  ├─ dbcore-domain/              # Entities, CellValue model, typed DbError, async ports (no I/O or Tokio)
│  ├─ dbcore-engine/              # DriverRegistry, SessionManager actors, QueryExecutor, ResultStore + spill
│  ├─ dbcore-sql/                 # Dialect-aware lexer splitter, classifier, proptest + cargo-fuzz target
│  ├─ dbcore-protocol/            # Wire DTOs, golden JSON fixtures, ts-rs TypeScript generator (gen-ts)
│  ├─ dbcore-driver-sqlite/       # rusqlite adapter (spawn_blocking + InterruptHandle)
│  ├─ dbcore-driver-postgres/     # tokio-postgres + rustls adapter (CancelToken, extended/simple protocol)
│  ├─ dbcore-driver-mysql/        # mysql_async + rustls adapter (KILL QUERY cancel)
│  ├─ dbcore-conformance/         # Shared driver conformance tests (service containers + opt-in Testcontainers)
│  └─ dbcored/                    # Sidecar binary: --stdio server, repl debug shell, Rust-side export
├─ extension/                     # Thin VS Code extension (TypeScript, Biome, Vitest, esbuild, vsce)
│  ├─ src/                        # CoreClient, ConnectionStore, ConnectionsView, QueryRunner, ResultsPanel
│  ├─ webview-grid/               # React + Glide Data Grid virtualized results panel
│  ├─ scripts/                    # Build, VSIX packaging, and core/grid/VSIX smoke tests
│  └─ test/                       # Unit tests and @vscode/test-electron E2E smoke test
├─ assets/
│  └─ brand/                      # Stratum SVG marks, lockups, favicons, app icons, social preview
├─ docs/
│  ├─ brand.md                    # Brand identity guidelines, color tokens, and asset specs
│  ├─ rust-vscode-db-client-blueprint.md
│  ├─ rust-db-client-naming-conventions.md
│  └─ development-plan.md
├─ AGENTS.md                      # Engineering, verification, and checkpoint guidelines
└─ CLAUDE.md                      # Agent-specific workflow notes
```

## Current status and roadmap

Quarry is built in gated phases defined in the [blueprint](docs/rust-vscode-db-client-blueprint.md) and tracked in the [phased development plan](docs/development-plan.md).

| Phase | Scope | Status |
| --- | --- | --- |
| **Phase 0: Walking skeleton** | Workspace scaffold, domain ports, SQLite driver, session actor engine, LSP/JSON-RPC protocol + TS codegen, thin extension, `linux-x64` VSIX smoke test | Complete |
| **Phase 1: MVP** | Spillable `ResultStore` with row cap & LRU, dialect SQL splitter (`dbcore-sql`), PostgreSQL & MySQL/MariaDB drivers + conformance suite, `SecretStorage` & TLS certificate config, schema explorer on separate metadata connection, Glide Data Grid virtualized results & cell inspector, CSV/JSON/SQL export, per-connection query history, 7-platform VSIX CI matrix (`linux-x64`, `linux-arm64`, `alpine-x64`, `darwin-x64`, `darwin-arm64`, `win32-x64`, `win32-arm64`) | Complete |
| **Phase 2: Daily driver & release** | In-process SSH tunnels (`dbcore-tunnel` with `russh` + `known_hosts` TOFU), environment tags & destructive-query confirmation, DB-enforced read-only mode, manual transactions, schema-aware LSP SQL completion, diagnostics bundle, macOS/Windows signing, Marketplace & Open VSX publish | Linux is first in the [release plan](docs/release.md). Full publication, signing verification, and the public observation period are pending. |
| **Phase 3: Deferred (v2+)** | Inline grid editing, SQL Server (`tiberius`), `EXPLAIN` viewer, server-side cursors, pluggable credential providers, `~/.ssh/config`, MessagePack paging, standalone CLI/Tauri reuse | Deferred until post-v1 demand |

## Getting started

### Prerequisites

Toolchain versions are pinned in the repository:

- **Rust:** `1.100.0` (see [`rust-toolchain.toml`](rust-toolchain.toml)) with `rustfmt`, `clippy`, and `cargo-deny`
- **Node.js:** `24.22.3` (see [`.node-version`](.node-version))
- **pnpm:** `12.23.0` (pinned in [`extension/package.json`](extension/package.json))

### Local development

1. Build the debug sidecar binary and install extension dependencies:

   ```sh
   cargo build --locked -p dbcored
   cd extension
   pnpm install --frozen-lockfile
   pnpm --include-workspace-root --workspace-concurrency=1 -r build
   ```

2. To iterate on Rust without repackaging a VSIX, set the machine-scoped VS Code setting `dbclient.core.path` to the absolute path of `target/debug/dbcored`, launch the VS Code Extension Development Host from `extension/`, and run **DB Client: Restart Core** after rebuilding Rust. Inspect sidecar logs in the **DB Client: Core** output channel.

3. To debug drivers or engine behavior without VS Code, run the standalone REPL:

   ```sh
   cargo run --locked -p dbcored -- repl
   ```

4. After changing protocol DTOs in `crates/dbcore-protocol`, regenerate the tracked TypeScript definitions in the same checkpoint:

   ```sh
   cargo run --locked -p dbcore-protocol --bin gen-ts
   ```

### Packaging a VSIX

From `extension/` on Linux x64 (or another supported target):

```sh
node scripts/package.mjs --target linux-x64
```

See [`extension/README.md`](extension/README.md) for user-facing commands, settings, and VSIX installation instructions.

## Verification

Local verification commands match the CI workflows in [`.github/workflows/ci.yml`](.github/workflows/ci.yml) and [`.github/workflows/driver-conformance.yml`](.github/workflows/driver-conformance.yml).

### Rust baseline

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
cargo check --locked -p dbcored --no-default-features
cargo deny check
```

### TypeScript and webview baseline

From `extension/`:

```sh
pnpm --include-workspace-root -r check
pnpm --include-workspace-root -r typecheck
pnpm --include-workspace-root -r test
pnpm --include-workspace-root --workspace-concurrency=1 -r build
```

### Integration and smoke tests

- **Driver conformance (opt-in Testcontainers for PostgreSQL, MySQL, and MariaDB):**

  ```sh
  cargo test --locked -p dbcore-conformance --test testcontainers -- --ignored
  ```

- **Million-row virtual grid smoke test (Playwright, from `extension/`):**

  ```sh
  QUARRY_CHROMIUM="$(command -v google-chrome)" node scripts/smoke-grid.mjs
  ```

- **Packaged VSIX end-to-end smoke test (from `extension/` on Linux):**

  ```sh
  xvfb-run -a node scripts/smoke-vsix.mjs quarry-linux-x64-*.vsix
  ```

## Documentation

- [Architecture blueprint](docs/rust-vscode-db-client-blueprint.md) — system design, trade-offs, protocol, security model, and roadmap
- [Rust naming conventions](docs/rust-db-client-naming-conventions.md) — Rust casing, semantic method prefixes, module layout, and domain naming rules enforced alongside Clippy
- [Phased development plan](docs/development-plan.md) — milestone breakdown, invariants, and phase exit gates
- [Extension user guide](extension/README.md) — VS Code usage, commands, settings, and VSIX smoke testing
- [Engineering guidelines](AGENTS.md) — build ownership, runtime contracts, formatting/lint rules, verification gates, and checkpoint workflow
- [Agent notes](CLAUDE.md) — quick reference for local sidecar debugging and checkpoint commits

## License

Quarry is licensed under the [Apache License 2.0](LICENSE).
