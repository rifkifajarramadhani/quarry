# Phase 1 remote verification retest

**Outcome: sign-off passed.** Remote-SSH and Dev Containers passed all five test cases (`R01`–`R05`), including the fixed remote SQLite open picker, remote CSV export picker, and rejection of desktop-local (`Show Local`) export destinations. Together with the Windows 11 WSL 2 verification recorded in [Milestone 1.6](../../development-plan.md#milestone-16-seven-platform-vsix-matrix-and-remote-verification), all three remote environments pass.

This retest validates commit `c6bff95` (`fix(extension): accept remote workspace file URIs in pickers`) against the P1 defect recorded in the [prior remote QA report](../2026-12-01T15-31-42+0700/phase-1-remote-qa.md). [Milestone 1.6](../../development-plan.md#milestone-16-seven-platform-vsix-matrix-and-remote-verification) · [Phase 1 roadmap](../../../README.md#current-status-and-roadmap) · [Runtime design](../../rust-vscode-db-client-blueprint.md#2-architecture-options-and-the-choice)

## Test environment

| Item | Value |
| --- | --- |
| Run completed | 2026-12-02 at 12:45:30 PST (UTC-08:00) |
| Tested revision | `c6bff951e90149e91254de2bb4399690f8680973` |
| Package | Quarry 0.1.0, locally built `linux-x64` VSIX |
| Package SHA-256 | `49ad941c0c804f930163bcefff2b8f17ac8f28fbfc11254ae8d285ed93a0ded8` |
| Desktop | VS Code 1.148.0 on Linux x64 (headless Xvfb container), isolated profile |
| Remote-SSH | Remote - SSH 0.128.0 with a disposable Ubuntu 24.04 SSH host in Docker |
| Dev Containers | Dev Containers 0.481.0 with a disposable Debian Bookworm container |
| Database | PostgreSQL 17.12 on a private test network, with `scram-sha-256` password authentication and TLS disabled for the fixture |

Playwright drove the packaged extension through the VS Code workbench over CDP using VS Code's actual remote file pickers (`showOpenDialog` and `showSaveDialog`). Container process inspection verified where `dbcored` ran. PostgreSQL supplied the client IP and active session counts. Credential inspection examined the desktop `state.vscdb` SecretStorage table, remote VS Code data and workspace files, sidecar `/proc/<pid>/{cmdline,environ}`, and desktop logs. The [execution log](execution-log.txt) records the observed values.

## Results

| Case | Title | Remote-SSH | Dev Containers | WSL |
| --- | --- | --- | --- | --- |
| R01 | Run a query on the workspace side | Pass. Grid showed `quarry-remote-fixture-8472`, `quarryqa`, and `172.18.0.3`; `dbcored` ran remotely (`/proc/614`); `pg_stat_activity` confirmed `172.18.0.3`. | Pass. Grid showed `quarry-remote-fixture-8472`, `quarryqa`, and `172.18.0.4`; `dbcored` ran remotely (`/proc/1060`); `pg_stat_activity` confirmed `172.18.0.4`. | Pass (2026-12-02 on Windows 11 + Ubuntu WSL 2) |
| R02 | Reuse a desktop-stored credential | Pass. Reloaded sidecar (`/proc/841`) queried with the saved password without prompting. Remote scan covered 49 files. | Pass. Reloaded sidecar (`/proc/1656`) queried with the saved password without prompting. Remote scan covered 55 files. | Pass (2026-12-02 on Windows 11 + Ubuntu WSL 2) |
| R03 | Open SQLite from a remote path | Pass. Opened `/workspace/remote-fixture.sqlite` via the remote picker and `SELECT n FROM smoke;` returned `8472`. | Pass. Opened `/workspace/remote-fixture.sqlite` via the remote picker and `SELECT n FROM smoke;` returned `8472`. | Pass (2026-12-02 smoke suite) |
| R04 | Export CSV to a remote path | Pass. Remote `/workspace/quarry-qa-output.csv` contained `marker,role,client_ip` and `quarry-remote-fixture-8472,quarryqa,172.18.0.3`; desktop had no file. `Show Local` desktop path was rejected with zero files written. | Pass. Remote `/workspace/quarry-qa-output.csv` contained `marker,role,client_ip` and `quarry-remote-fixture-8472,quarryqa,172.18.0.4`; desktop had no file. `Show Local` desktop path was rejected with zero files written. | Covered by shared `resolveCoreHostPath` unit tests |
| R05 | Release sessions on window close | Pass. Sidecar exited and PostgreSQL reported zero remaining TCP sessions for `quarryqa`. | Pass. Sidecar exited and PostgreSQL reported zero remaining TCP sessions for `quarryqa`. | Pass (2026-12-02 smoke suite) |

## Defect verification

The inverted `scheme === "file"` guards in [query-runner.ts](../../../extension/src/query/query-runner.ts#L138-L148) and [results-panel.ts](../../../extension/src/results/results-panel.ts#L403-L410) were replaced with [resolveCoreHostPath](../../../extension/src/core/host-path.ts#L22-L67):

- Remote workspace paths (`scheme === "file"` inside the workspace extension host) opened SQLite and exported CSV cleanly in both Remote-SSH and Dev Containers.
- Explicitly selecting a desktop-local destination via **Show Local** (`scheme === "vscode-local"`) in the remote save picker was rejected with `Choose a path on the remote workspace filesystem: the Quarry core runs remotely and cannot write to a local file path.` and wrote no file on either side.
- Desktop `state.vscdb` stored 2 encrypted SecretStorage records with zero plaintext occurrences across desktop storage, 51 desktop logs, 49 Remote-SSH files, 55 Dev Containers files, and both remote `dbcored` process environments and command lines.
