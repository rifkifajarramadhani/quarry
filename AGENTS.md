# Quarry engineering guidelines

Read the [project blueprint](docs/rust-vscode-db-client-blueprint.md) before changing
architecture, database behavior, protocol, UI, or packaging. Follow the
[Rust naming conventions](docs/rust-db-client-naming-conventions.md) for Rust
symbols, module layout, and domain naming. Use the blueprint roadmap to resolve
phase scope, and read any directory-specific guidance that applies.

## Build order and ownership

- Phase 0 proves one path end to end. Run a SQLite query from the VS Code
  editor, show the first 200 rows, and smoke-test the Linux x64 VSIX. Add
  PostgreSQL, MySQL/MariaDB, and the broader platform matrix in the MVP phase.
- `extension/` owns VS Code commands, settings, secrets, sidecar lifecycle,
  and UI. The grid in `extension/webview-grid/` uses typed messages through
  the extension host to fetch pages. Keep SQL parsing and execution in Rust.
- `crates/dbcore-domain` owns entities, errors, and ports. Keep it free of I/O,
  Tokio, database-specific drivers, and transport types. `dbcore-engine`
  implements the use cases against domain ports. Drivers implement those ports
  and are registered behind Cargo features by the `dbcored` binary.
- `dbcore-sql` owns dialect-aware SQL splitting and classification.
  `dbcore-protocol` owns wire DTOs and generates TypeScript types. `dbcored`
  wires the adapters and serves LSP-framed JSON-RPC over stdio.

## Runtime contracts

- Spawn one sidecar lazily per VS Code window in the workspace extension host.
  Reserve stdout for protocol frames and send structured logs to stderr.
  On crash or health-check failure, invalidate sessions and result handles,
  restart the process, and offer reconnection. Never replay SQL automatically.
- Keep one owner per session connection and use a separate metadata connection
  for schema browsing. Cancel through the driver's cancel handle and make
  repeated `db/cancel` requests safe. Preserve the user's SQL and send an
  editor selection verbatim.
- Return a query ID promptly, send progress events, and fetch rows on demand.
  Enforce the 2,000-row page limit at the RPC boundary. Keep the engine's
  memory and row caps, disk spill, backpressure, and result cleanup intact.
  Keep export in Rust and the grid's page cache bounded.
- Keep wire changes additive within a protocol major version. Check
  `protocolVersion` during initialization, branch on stable error codes, and
  preserve exact decimals and integers outside JavaScript's safe range as
  strings. Regenerate TypeScript from Rust DTOs in the same checkpoint. Fail
  CI if fresh output differs from the tracked types. Edit the DTOs or generator
  to change those types.
- Keep credentials in VS Code `SecretStorage`. Pass them to the core over
  stdio only when needed. Redact secrets even in trace logs, diagnostics, and
  error payloads. Keep SQL and parameter values out of logs by default. Verify
  TLS certificates and SSH host keys according to the profile and blueprint.
- Validate webview messages at the extension boundary. Use a nonce-based CSP,
  restrict local resources to bundled assets, render database values as text,
  and use VS Code theme variables. Use disposable test databases and synthetic
  data for query and export tests.

## Formatting, linting, and type checks

- Rust uses `rustfmt` and Clippy. Run `cargo fmt --all` to format and use the
  pinned project toolchain. Follow the
  [Rust naming conventions](docs/rust-db-client-naming-conventions.md): use
  `snake_case` for files, modules, functions, and variables; `UpperCamelCase`
  for types and traits (acronyms as one word, e.g., `TlsMode`, `SqlError`,
  `SqliteDriver`); semantic method prefixes (`as_`/`to_`/`into_`, direct
  getters without `get_`, fallible constructors with `try_new` or `create_*`,
  boolean predicates with `is_`/`has_`/`can_`/`should_`); modern Rust 2018+
  module layout (`foo.rs` + `foo/` instead of `mod.rs` in crate `src/`); and
  non-colliding domain names (`CellValue`, `ResultRow`, `DatabaseDriver`,
  `DbConnection`, `execute_query`, `cancel_query`). Workspace Clippy enforces
  `wrong_self_convention` and `module_name_repetitions`. Propagate recoverable
  failures with typed errors.
- Keep Quarry's concrete monorepo and crate layout defined in
  `Build order and ownership` and the [project blueprint](docs/rust-vscode-db-client-blueprint.md)
  (treat the generic directory sketch in section 4 of the naming guide as
  conceptual only).
- TypeScript, TSX, and JSON use the checked-in Biome configuration for formatting
  and lint. Keep TypeScript strict and run `tsc --noEmit` against the extension
  and the webview projects. Use kebab-case for ordinary source filenames,
  PascalCase for components and types, and camelCase for functions. Narrow
  `unknown` at message boundaries.
- Format only the intended edits. Use UTF-8, LF, a final newline, and no
  trailing whitespace in authored text files. Keep Markdown headings in
  sentence case and fence commands with their language.
- Treat warnings, type errors, and formatting drift as failures. Fix the
  source of the finding. A necessary suppression must target one finding and
  explain why it is safe at that line. Keep formatter, lint, and compiler
  settings strict. Keep local checks and CI on the same commands and locked
  dependencies.

## Verification

The commands below define the gates for the planned scaffold. Use the checked-in
scripts and supported feature combinations as they land. Record a missing
manifest, script, or service as an unrun check. For a docs-only change, check
links, instruction consistency, and whitespace.

- At each Rust checkpoint, run the format check and scope Clippy and tests to
  the affected packages with `-p <package>`. Exercise any changed driver
  feature configuration, including a minimal build when feature wiring changes.
- At each TypeScript checkpoint, run the `check` script for Biome, `typecheck`
  for strict compiler checks, and `test` for affected unit tests. Use the
  package manager pinned by the scaffold and cover both packages for a change
  that crosses the extension/webview boundary.
- At task handoff, run the applicable full gates. From the Cargo workspace
  root, the Rust baseline is:

  ```sh
  cargo fmt --all -- --check
  cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
  cargo test --locked --workspace --all-features
  cargo deny check
  ```

  Run the full TypeScript checks, unit tests, and build for affected packages.
  Run the generated-type drift check for protocol changes. Run the affected
  driver integration suites and VSIX smoke tests when their paths change.
- Match the test to the failure. Cover dialect edge cases in splitter tests,
  paging and spill limits with a fake driver, and protocol compatibility with
  golden JSON fixtures. Prove that cancellation stops work on a real database.
  Use the VS Code extension host for lifecycle wiring and Playwright for grid
  behavior. A SQLite query through the packaged extension is the Phase 0 gate.

## Commits and checkpoints

Use imperative Conventional Commit subjects in the form `type(scope): summary`.
Keep one logical change per commit. Use scopes such as `core`, `protocol`,
`extension`, `grid`, `ci`, or `agents`. Examples include
`feat(core): add SQLite query execution`, `fix(protocol): preserve large integers`,
and `docs(agents): define Quarry engineering workflow`.

1. Check the Git status and plan checkpoints before editing. Give each
   checkpoint its proposed commit subject. A focused change can be one checkpoint.
2. Implement one independently reviewable change with its required tests,
   generated artifacts, and documentation. Update a tracked task checkbox in
   the checkpoint that completes it.
3. Run the focused checks and fix failures before committing. Check whitespace
   in the worktree and index with `git diff --check` and
   `git diff --cached --check`.
4. Stage explicit paths or hunks with `git add <paths>` or `git add -p`. Verify
   the proposed commit contains only your checkpoint and preserve unrelated
   staged and unstaged work. Never use `git add .` or `git add -A`.
5. Commit on the current branch as soon as the focused checks pass. This is
   the standing local checkpoint workflow. Finish that commit before editing
   the next checkpoint. Fix hook failures and retry with hooks enabled. Put
   later fixes in a new commit. Get explicit authorization before pushing,
   force-pushing, or rewriting history.
6. At handoff, check `git status --short` and report commit IDs, checks run,
   and any blockers. A checkpoint is complete once committed. In a directory
   without Git metadata, deliver the verified files and report the commit as
   blocked.

## Documentation and pull requests

Update affected documentation in the same checkpoint as changes to user
behavior, protocol contracts, settings, or architecture. Describe implemented
behavior and phase status accurately. Keep credentials, local databases, result
exports, spill files, logs, and build output out of Git. Commit lockfiles and
tracked generated types.

For pull requests, include the change, verification commands, and any protocol,
settings, or packaging impact. Include screenshots or a recording for visible
changes and link the issue when available.
