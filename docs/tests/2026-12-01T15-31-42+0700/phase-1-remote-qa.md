# Phase 1 remote verification

**Outcome: sign-off blocked.** Remote-SSH and Dev Containers passed PostgreSQL query execution, desktop credential storage, and session cleanup. Both environments rejected valid remote filesystem paths when opening SQLite and exporting CSV. The WSL run requires a Windows host with WSL.

This run covers the remaining remote checklist item in Milestone 1.6. Quarry runs `dbcored` in the workspace environment and stores connection passwords in the desktop's VS Code SecretStorage. SQL queries, SQLite files, and CSV exports exercise that split from the editor through the packaged extension. [Milestone 1.6](../../development-plan.md#milestone-16-seven-platform-vsix-matrix-and-remote-verification) · [Phase 1 roadmap](../../../README.md#current-status-and-roadmap) · [Runtime design](../../rust-vscode-db-client-blueprint.md#2-architecture-options-and-the-choice)

## Test environment

| Item | Value |
| --- | --- |
| Run completed | 2026-12-01 at 15:31:42 WIB (UTC+07:00) |
| Tested revision | `f12030877f4c047b371ba326ff331726765ea741` |
| Package | Quarry 0.1.0, locally built `linux-x64` VSIX |
| Package SHA-256 | `17c0456807042d3dcf2adbec7bfc2b18e09555a07dd6715e618c11342b813240` |
| Desktop | VS Code 1.148.0 on Linux x64, isolated profile |
| Remote-SSH | Remote - SSH 0.124.0 with a disposable Ubuntu 24.04 SSH host in Docker |
| Dev Containers | Dev Containers 0.459.1 with a disposable Debian Bookworm container |
| Database | PostgreSQL 17.12 on a private test network, with password authentication and TLS disabled for the fixture |

Playwright drove the packaged extension through the VS Code workbench. Docker process inspection verified where `dbcored` ran. PostgreSQL supplied the client IP and connection state. The credential check examined the desktop SecretStorage database, the remote VS Code state and workspace files, and sidecar process arguments and environment. The [execution log](execution-log.txt) records the observed values and errors.

## Test cases

| ID | Title | Preconditions | Steps | Test data | Expected result | Priority (P0–P3) | Type |
| --- | --- | --- | --- | --- | --- | --- | --- |
| R01 | Run a query on the workspace side | VSIX installed in the remote extension host and PostgreSQL reachable from the workspace | Add the PostgreSQL connection, run `probe.sql` from the editor, and inspect the process and `pg_stat_activity` | Row marker `quarry-remote-fixture-8472`, role `quarryqa` | Grid displays the marker and role. The packaged `dbcored` runs in the workspace and PostgreSQL sees the workspace IP. | P0 | E2E |
| R02 | Reuse a desktop-stored credential | R01 completed with a password saved through Quarry | Reload the VS Code window, rerun the query, and inspect desktop and remote state | Synthetic PostgreSQL password | Query succeeds without prompting. The desktop has an encrypted SecretStorage record. Remote state, logs, process args, and environment contain no plaintext credential. | P0 | E2E |
| R03 | Open SQLite from a remote path | SQLite file exists in `/workspace` on the remote side | Run **DB Client: Open SQLite Database…** and confirm the fixture in the file picker | `/workspace/remote-fixture.sqlite`, table `smoke` with `n = 8472` | Quarry opens the database so the editor can query it. | P1 | E2E |
| R04 | Export CSV to a remote path | R01 produced a completed result and `/workspace` is writable | Run **DB Client: Export Result…**, choose CSV, and confirm a new path in the remote save picker | `/workspace/quarry-qa-output.csv` and the R01 result | Remote CSV contains the expected header and row. The desktop does not receive a file at that path. | P1 | E2E |
| R05 | Release sessions on window close | Each remote window has an open PostgreSQL session | Close both VS Code windows, inspect each workspace, and query `pg_stat_activity` | One connected session per workspace | Both sidecars exit and PostgreSQL reports zero remaining TCP sessions for `quarryqa`. | P1 | Integration |

### Observations

| Case | Remote-SSH | Dev Containers | WSL |
| --- | --- | --- | --- |
| R01 | Pass. Grid showed the fixture and PostgreSQL saw `172.20.0.3`. | Pass. Grid showed the fixture and PostgreSQL saw `172.20.0.4`. | Blocked |
| R02 | Pass. A new sidecar queried using the saved password. The remote scan covered 40 files. | Pass. A new sidecar queried using the saved password. The remote scan covered 56 files. | Blocked |
| R03 | Fail. Quarry rejected the SQLite path. | Fail. Quarry rejected the SQLite path. | Blocked |
| R04 | Fail. Quarry rejected the output path and no CSV was created. | Fail. Quarry rejected the output path and no CSV was created. | Blocked |
| R05 | Pass. The sidecar exited and the database session closed. | Pass. The sidecar exited and the database session closed. | Blocked |

The PostgreSQL fixture rejected passwordless connections over the workspace network. Both saved profiles had their own encrypted entries in the desktop SecretStorage database. The inspected remote files contained neither the plaintext fixture password nor the SecretStorage keys. The inspected desktop logs also contained no plaintext fixture password. [Authentication and storage evidence](execution-log.txt)

## P1 defect: remote file pickers reject workspace paths

**Severity: high.** The default SQLite open command and the CSV export flow are blocked in both tested remote modes. The SQLite fixture was present on the remote filesystem and appeared in the picker. The CSV destination was selected in the remote save picker. [Picker output](execution-log.txt)

| Command | Expected | Actual |
| --- | --- | --- |
| **DB Client: Open SQLite Database…** | Opens `/workspace/remote-fixture.sqlite`. | `Choose a database path on the remote workspace filesystem: the Quarry core runs remotely.` |
| **DB Client: Export Result…** | Writes the result to `/workspace/quarry-qa-output.csv`. | `Choose a path on the remote workspace filesystem: the Quarry core runs remotely and cannot write to a local file path.` No CSV was created on either side. |

The likely cause is the `scheme === "file"` guard in each command. Both guards reject such URIs when a remote is active. VS Code documents that `file:` normally identifies a remote file inside a remote Node.js extension host. [SQLite guard](../../../extension/src/query/query-runner.ts#L132-L144) · [Export guard](../../../extension/src/results/results-panel.ts#L397-L408) · [VS Code URI behavior](https://code.visualstudio.com/api/advanced-topics/remote-extensions#execution-location-and-access-to-client-resources)

## Retest and exit criteria

1. Verify that R03 opens the SQLite fixture and that `SELECT n FROM smoke;` returns `8472`. Verify that R04 writes the expected CSV to the remote filesystem and test how the picker handles an explicitly desktop-local destination.
2. Keep the SQLite and CSV assertions in the Playwright packaged-VSIX smoke flow. Assert the query result and file contents. Use the actual remote picker to exercise VS Code's URI handling.
3. Rerun all five cases in Remote-SSH and Dev Containers. Run the same cases in a VS Code WSL window on Windows and confirm that the credential record stays on the Windows desktop side.
4. Close the remote checklist item after all three environments pass.
