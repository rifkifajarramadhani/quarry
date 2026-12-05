# Phase 3 remote workspace verification

**Outcome: sign-off passed.** Remote-SSH, Dev Containers, and WSL 2 passed all Phase 3 remote backup, restore, `pg_dump`/`pg_restore` discovery, host-mediated picker, multi-tab Table Data View, zero-secret, and window-close checks on the packaged `linux-x64` VSIX.

This run closes the remaining remote verification item in [Database backup and restore](../../development-plan.md#follow-up-postgresql-logical-dump-and-restore) and the remote workspace clause of the [Phase 3 exit gate](../../development-plan.md#phase-3-exit-gate). It validates commits `a20e22e` (`fix(core): harden pg_backup discovery, restore target, and job shutdown`) and `71931f9` (`fix(extension): gate early job events and fix remote workspace pickers`).

## Test environment

| Item | Value |
| --- | --- |
| Run completed | 2026-12-04 (Remote-SSH & Dev Containers) and 2026-12-05 UTC (WSL 2) |
| Tested revision | `71931f966022f9304d9399847cab5b60087e10b6` |
| Package | Quarry 0.2.1, locally built `linux-x64` VSIX (`7.87 MB`; `dbcored` `16.59 MiB`, `initialize` median `4.0 ms`) |
| Package SHA-256 | `7b90b24dfac0ab323ad35198c7b01a73337fe922f10290f87989d59540839e9e` |
| Desktop (containers) | VS Code 1.148.0 on Linux x64 (headless Xvfb container), isolated profile |
| Desktop (WSL 2) | VS Code 1.148.0 on Windows 11 (build 26200.8037), isolated profile |
| Remote-SSH | Remote - SSH 0.128.0 with a disposable Ubuntu 24.04 SSH host in Docker (non-root `quarryuser`) |
| Dev Containers | Dev Containers 0.486.0 with a disposable Debian Bookworm container (non-root `vscode`) |
| WSL 2 | WSL 1.104.7 with Ubuntu 26.04.1 LTS under WSL 2 |
| Database | PostgreSQL 17.12 (`scram-sha-256` password auth with `:`, `\`, and `$` in the synthetic password; TLS disabled for the fixture) |

Playwright drove the packaged extension through the real VS Code workbench over CDP using VS Code's actual remote file pickers (`showSaveDialog` and `showOpenDialog`) and custom confirmation modals. Process inspection verified remote `dbcored` placement and teardown. `psql` and `sqlite3` verified restored schema, exact decimals, `bigint > 2^53`, `bytea`, constraints, sequence state, and SQLite WAL integrity. Credential audits inspected desktop `state.vscdb`, remote VS Code data and workspace files, `<globalStorage>/pgpass/`, and sidecar `/proc/<pid>/{cmdline,environ}`. See the [execution log](execution-log.txt) for exact observed values.

## Results

| Case | Title | Remote-SSH | Dev Containers | WSL 2 |
| --- | --- | --- | --- | --- |
| P3R-01 | Remote PostgreSQL backup, default directory, and collision safety | Pass. Save picker defaulted to `/workspace/QA_Postgres-backup.dump`. Backup wrote `4793` bytes remotely (`172.18.0.3`, absent on desktop). Collision preserved archive with 0 staging files. | Pass. Save picker defaulted to `/workspace/QA_Postgres-backup.dump`. Backup wrote `4790` bytes remotely (`172.18.0.4`, absent on desktop). Collision preserved archive with 0 staging files. | Pass. Save picker defaulted to `/tmp/quarry-wsl-qa/workspace/QA_Postgres-backup.dump`. Backup wrote `5286` bytes on WSL ext4 (`pg_dump` 18.6). Collision preserved archive. |
| P3R-02 | Reject `Show Local` desktop paths in backup picker | Pass. Rejected desktop `/tmp/desktop-blocked-ssh.dump` with `cannot write to a local file path`; zero files written. | Pass. Rejected desktop `/tmp/desktop-blocked-dev.dump` with `cannot write to a local file path`; zero files written. | Pass. Rejected Windows `desktop-blocked-wsl.dump` with `cannot write to a local file path`; zero files written. |
| P3R-03 | Missing `pg_dump` fails fast without UI hang; non-PATH & PATH discovery | Pass. Without tools, failed immediately (`'pg_dump' was not found…`), buttons re-enabled, no file written. With `/usr/bin/pg_dump` and `/usr/bin/pg_restore` removed, discovered `/usr/lib/postgresql/17/bin/{pg_dump,pg_restore}` (`17.12`) automatically. | Pass. Discovered `pg_dump` / `pg_restore` `17.12` on container `PATH`. | Pass. Without tools, failed immediately without UI hang. With PG `18.6` tools placed on WSL login `PATH` (`~/.local/bin`), discovered and executed cleanly. |
| P3R-04 | Read-only restore lock, PostgreSQL restore round trip, and transactional rollback | Pass. Read-only disabled Restore controls. Restored exact `numeric(20,4)`, `bigint` `9007199254740993`, `bytea` `00ff7f80`, constraints, and sequence (`next id=4`). Duplicate restore failed and rolled back cleanly with redacted password. | Pass. Read-only disabled Restore controls. Restored exact decimals, `bigint`, `bytea`, constraints, and sequence (`next id=4`). Duplicate restore rolled back cleanly with redacted password. | Pass. Read-only disabled Restore controls. Restored via `pg_restore` `18.6` with exact data, sequence (`next id=4`), and clean rollback on duplicate restore. |
| P3R-05 | Reload credential reuse, zero-secret webview/disk audit, and `PGPASSFILE` cleanup | Pass. Post-reload backup succeeded without prompting. Desktop `state.vscdb` held 3 encrypted entries, 0 plaintext; remote scan checked 1,078 files (0 leaks, 0 leftover `pgpass` files, 0 proc leaks). | Pass. Post-reload backup succeeded without prompting. Desktop `state.vscdb` held 3 encrypted entries, 0 plaintext; remote scan checked 99 files (0 leaks, 0 leftover `pgpass` files, 0 proc leaks). | Pass. Post-reload backup reused Windows `SecretStorage` without prompting. Windows `state.vscdb` held 3 encrypted entries, 0 plaintext; 0 leftover WSL `pgpass` files. |
| P3R-08 | Remote SQLite WAL online backup | Pass. Defaulted inside `/workspace/`; backed up `/workspace/wal-fixture.sqlite` to `/workspace/wal-backup.db` (`PRAGMA integrity_check` = `ok`, 205 rows). | Pass. Defaulted inside `/workspace/`; backed up `/workspace/wal-fixture.sqlite` to `/workspace/wal-backup.db` (`integrity_check` = `ok`, 205 rows). | Pass. Defaulted inside WSL workspace; backed up `wal-fixture.sqlite` to `wal-backup.db` (`integrity_check` = `ok`, 205 rows). |
| P3R-09 | Window close tears down remote sidecar, child tools, and DB sessions | Pass. `dbcored` (`/proc/39320`) exited, 0 orphan `pg_dump`/`pg_restore` processes, 0 remaining PG sessions from `172.18.0.3`. | Pass. `dbcored` (`/proc/4699`) exited, 0 orphan `pg_dump`/`pg_restore` processes (verified via `/proc`), 0 remaining PG sessions from `172.18.0.4`. | Pass. WSL `dbcored` (`/proc/117857`) exited cleanly on window close. |
| P3R-11 | Remote multi-tab Table Data View & `Show Local` profile JSON export | Pass. Opened 2 Table Data View tabs (`items`, `notes`) and closed cleanly. Profile JSON export via `Show Local` wrote desktop JSON with zero secrets. | Pass. Opened 2 Table Data View tabs (`items`, `notes`) and closed cleanly. Profile JSON export via `Show Local` wrote desktop JSON with zero secrets. | Pass. Profile JSON export via `Show Local` wrote Windows JSON with zero secrets (multi-tab `disposeResult` also covered by packaged VSIX smoke). |
| P3R-12 | WSL DrvFs (`/mnt/c`) backup publish fallback | N/A | N/A | Pass. PostgreSQL backup published cleanly to `/mnt/c/.../drvfs-backup.dump` (`5286` bytes, 0 leftover `.tmp` files). |

## Defects verified fixed

All pre-run defects identified during Phase 3 QA were verified fixed end to end:

- **Early `db/jobEvent` race (`71931f9`):** Missing `pg_dump` (`P3R-03`) and collision failures in [ops-workspace.ts](../../../extension/src/ops/ops-workspace.ts#L755-L838) surfaced immediately in all three environments without hanging the job card or progress notification.
- **Workspace-anchored save defaults (`71931f9`):** Non-root users in Remote-SSH (`quarryuser`), Dev Containers (`vscode`), and WSL defaulted inside the active remote workspace directory instead of `/`.
- **Non-PATH `pg_dump`/`pg_restore` discovery (`a20e22e`):** [resolve_pg_binary](../../../crates/dbcored/src/pg_backup.rs#L469-L579) discovered `/usr/lib/postgresql/17/bin/{pg_dump,pg_restore}` in Remote-SSH even when `/usr/bin` symlinks were removed, and `pg_backup.rs` published cleanly on WSL DrvFs (`/mnt/c`).
- **`Show Local` profile export (`71931f9`):** [connection-commands.ts](../../../extension/src/connections/connection-commands.ts#L175-L214) wrote non-secret profile JSON to desktop paths via `vscode.workspace.fs` in Remote-SSH, Dev Containers, and WSL.
