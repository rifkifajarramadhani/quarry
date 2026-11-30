@AGENTS.md

# Claude Code in Quarry

Quarry is a VS Code database client with a thin TypeScript extension and a
Rust sidecar named `dbcored`. The [blueprint](docs/rust-vscode-db-client-blueprint.md)
defines the architecture and phase gates. Start with the SQLite editor-to-grid
path and the Linux x64 VSIX smoke test.

Use the task list to record each checkpoint and its proposed Conventional
Commit subject before editing. Run the focused checks, inspect the staged
diff, and commit on the current branch before opening the next checkpoint.
Follow the [shared verification rules](AGENTS.md#verification) for the final
checks and the [checkpoint workflow](AGENTS.md#commits-and-checkpoints) for the
handoff.

For sidecar debugging, reproduce with a disposable database. Once the debug
binary exists, set `dbclient.core.path` to `target/debug/dbcored`, run the
extension in the VS Code Extension Development Host, and inspect the
`DB Client: Core` output. Keep stdout reserved for protocol traffic and keep
credentials out of traces.
