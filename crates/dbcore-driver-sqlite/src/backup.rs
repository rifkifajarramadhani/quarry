//! Online SQLite backup using `rusqlite::backup::Backup` on a dedicated OS thread.
//!
//! Safety guarantees:
//! - Opens a dedicated read-only source connection (`SQLITE_OPEN_READ_ONLY`).
//! - Never blocks Tokio async or `spawn_blocking` workers.
//! - Writes to a private sibling staging file and publishes without overwriting
//!   via `hard_link` + `remove_file` (with a `create_new` copy fallback on
//!   filesystems that lack hard links).
//! - Caps continuous-writer restarts and stalls so backups fail cleanly instead
//!   of spinning indefinitely.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dbcore_domain::{DbError, ErrorCode};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};

use crate::error::map_error;

/// Pages copied per backup step so concurrent readers/writers stay responsive.
const PAGES_PER_STEP: i32 = 256;
/// Brief pause between steps to yield locks and throttle I/O.
const STEP_PAUSE: Duration = Duration::from_millis(5);
/// Maximum number of times `remaining` may increase (due to concurrent writes)
/// before failing fast.
const MAX_RESTARTS: u32 = 3;
/// Maximum wall time without forward progress before failing.
const NO_PROGRESS_LIMIT: Duration = Duration::from_secs(30);
/// Size threshold above which an advisory warning is surfaced.
const LARGE_DB_WARN_BYTES: u64 = 512 * 1024 * 1024;
/// Busy timeout on the dedicated read-only source connection.
const SOURCE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// Staging file prefix used for RAII cleanup and stale file sweeps.
const STAGING_PREFIX: &str = ".quarry-backup-";

static STAGING_NONCE: AtomicU64 = AtomicU64::new(1);

/// Progress snapshot reported during an online SQLite backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupProgress {
    pub completed_pages: u64,
    pub total_pages: u64,
    pub warning: Option<String>,
}

/// Summary returned after an online SQLite backup publishes cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupOutcome {
    pub target_path: PathBuf,
    pub bytes_written: u64,
    pub total_pages: u64,
    pub warning: Option<String>,
}

/// Runs an online SQLite backup on a dedicated named OS thread.
///
/// The caller awaits the returned future without blocking Tokio's async or
/// `spawn_blocking` pools.
pub async fn run_sqlite_backup<F>(
    source_path: PathBuf,
    target_path: PathBuf,
    cancelled: Arc<AtomicBool>,
    on_progress: F,
) -> Result<BackupOutcome, DbError>
where
    F: Fn(BackupProgress) + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let spawn_result = std::thread::Builder::new()
        .name("quarry-sqlite-backup".into())
        .spawn(move || {
            let outcome =
                run_sqlite_backup_blocking(&source_path, &target_path, &cancelled, &on_progress);
            let _ = tx.send(outcome);
        });
    if let Err(err) = spawn_result {
        return Err(DbError::internal(format!(
            "cannot spawn SQLite backup thread: {err}"
        )));
    }
    rx.await
        .map_err(|_| DbError::internal("SQLite backup thread exited unexpectedly"))?
}

/// Removes stale `.quarry-backup-*.tmp` files in `dir` left behind by crashed processes.
pub fn remove_stale_backups(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(STAGING_PREFIX)
            && name.ends_with(".tmp")
            && fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

fn run_sqlite_backup_blocking<F>(
    source_path: &Path,
    target_path: &Path,
    cancelled: &AtomicBool,
    on_progress: &F,
) -> Result<BackupOutcome, DbError>
where
    F: Fn(BackupProgress),
{
    validate_clean_absolute_path(source_path, "source database path")?;
    validate_clean_absolute_path(target_path, "backup target path")?;

    let source_meta = fs::metadata(source_path).map_err(|err| {
        DbError::new(
            ErrorCode::Internal,
            format!("cannot read source SQLite database: {err}"),
        )
    })?;
    if !source_meta.is_file() {
        return Err(DbError::new(
            ErrorCode::Internal,
            "source SQLite path is not a regular file",
        ));
    }

    let target_parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            DbError::new(
                ErrorCode::Internal,
                "backup target path has no parent directory",
            )
        })?;
    if !target_parent.is_dir() {
        return Err(DbError::new(
            ErrorCode::Internal,
            "backup destination directory does not exist",
        ));
    }

    if let (Ok(src_canon), Ok(parent_canon)) = (
        fs::canonicalize(source_path),
        fs::canonicalize(target_parent),
    ) && let Some(file_name) = target_path.file_name()
        && parent_canon.join(file_name) == src_canon
    {
        return Err(DbError::new(
            ErrorCode::Internal,
            "backup destination cannot be the same file as the source database",
        ));
    }

    // Fail fast if the destination already exists (atomic enforcement still happens at publish).
    if target_path.exists() {
        return Err(DbError::new(
            ErrorCode::Internal,
            "backup destination already exists; choose a new file path to avoid overwriting",
        ));
    }

    let source_bytes = source_meta.len();
    let wal_bytes = wal_sidecar_len(source_path);
    let estimated_bytes = source_bytes.saturating_add(wal_bytes);

    if let Some(available) = available_disk_bytes(target_parent)
        && available < estimated_bytes
    {
        return Err(DbError::new(
            ErrorCode::Internal,
            format!(
                "insufficient disk space for backup: need at least {} bytes, {} bytes available",
                estimated_bytes, available
            ),
        ));
    }

    let warning = if estimated_bytes > LARGE_DB_WARN_BYTES {
        Some(format!(
            "Source database is {:.1} MiB; online backup may take a while.",
            estimated_bytes as f64 / (1024.0 * 1024.0)
        ))
    } else {
        None
    };

    if cancelled.load(Ordering::SeqCst) {
        return Err(DbError::cancelled());
    }

    let staging = StagingGuard::create(target_parent)?;

    // Open source read-only on its own connection so live session traffic continues unimpeded.
    let src_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let src = Connection::open_with_flags(source_path, src_flags).map_err(map_error)?;
    src.busy_timeout(SOURCE_BUSY_TIMEOUT).map_err(map_error)?;

    // Open staging destination with fast non-journaled pragmas; durability is enforced via
    // a single sync_all() after closing the connection and before atomic publish.
    let dst_flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut dst = Connection::open_with_flags(staging.path(), dst_flags).map_err(map_error)?;
    dst.execute_batch(
        "PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF; PRAGMA temp_store = MEMORY;",
    )
    .map_err(map_error)?;

    let total_pages = {
        let backup = Backup::new(&src, &mut dst).map_err(map_error)?;
        let mut last_remaining: Option<i32> = None;
        let mut restarts: u32 = 0;
        let mut last_progress_at = Instant::now();

        loop {
            if cancelled.load(Ordering::SeqCst) {
                return Err(DbError::cancelled());
            }

            let step = backup.step(PAGES_PER_STEP).map_err(map_error)?;
            let progress = backup.progress();
            let pagecount = progress.pagecount.max(0);
            let remaining = progress.remaining.max(0);
            let completed = pagecount.saturating_sub(remaining);

            if let Some(prev) = last_remaining {
                if remaining < prev {
                    last_progress_at = Instant::now();
                } else if remaining > prev {
                    restarts = restarts.saturating_add(1);
                    if restarts > MAX_RESTARTS {
                        return Err(DbError::new(
                            ErrorCode::Timeout,
                            "SQLite backup restarted too many times due to heavy concurrent writes; retry during a quieter window",
                        ));
                    }
                    last_progress_at = Instant::now();
                } else if last_progress_at.elapsed() >= NO_PROGRESS_LIMIT {
                    return Err(DbError::new(
                        ErrorCode::Timeout,
                        "SQLite backup stalled without making progress; retry when write locks clear",
                    ));
                }
            } else {
                last_progress_at = Instant::now();
            }
            last_remaining = Some(remaining);

            on_progress(BackupProgress {
                completed_pages: u64::try_from(completed).unwrap_or(0),
                total_pages: u64::try_from(pagecount).unwrap_or(0),
                warning: warning.clone(),
            });

            match step {
                StepResult::Done => {
                    break u64::try_from(pagecount).unwrap_or(0);
                }
                StepResult::More | StepResult::Busy | StepResult::Locked => {
                    std::thread::sleep(STEP_PAUSE);
                }
                _ => {
                    std::thread::sleep(STEP_PAUSE);
                }
            }
        }
    };

    // Close both SQLite connections before syncing and publishing the staging file.
    if let Err((_, err)) = dst.close() {
        return Err(map_error(err));
    }
    let _ = src.close();

    if cancelled.load(Ordering::SeqCst) {
        return Err(DbError::cancelled());
    }

    // Flush the finished staging file to stable storage once before publish.
    let file = File::open(staging.path()).map_err(|err| {
        DbError::new(
            ErrorCode::Internal,
            format!("cannot reopen staging backup file: {err}"),
        )
    })?;
    file.sync_all().map_err(|err| {
        DbError::new(
            ErrorCode::Internal,
            format!("failed to flush backup file to disk: {err}"),
        )
    })?;
    let bytes_written = file
        .metadata()
        .map_err(|err| {
            DbError::new(
                ErrorCode::Internal,
                format!("cannot stat backup file: {err}"),
            )
        })?
        .len();
    drop(file);

    // Point of no return: atomically publish without overwriting an existing destination.
    staging.publish_no_overwrite(target_path)?;

    Ok(BackupOutcome {
        target_path: target_path.to_path_buf(),
        bytes_written,
        total_pages,
        warning,
    })
}

/// Validates that a path is absolute and contains no parent-directory traversal.
fn validate_clean_absolute_path(path: &Path, label: &str) -> Result<(), DbError> {
    if path.as_os_str().is_empty() {
        return Err(DbError::new(
            ErrorCode::Internal,
            format!("{label} is empty"),
        ));
    }
    if !path.is_absolute() {
        return Err(DbError::new(
            ErrorCode::Internal,
            format!("{label} must be an absolute path"),
        ));
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(DbError::new(
                ErrorCode::Internal,
                format!("{label} must not contain '..' components"),
            ));
        }
    }
    Ok(())
}

fn wal_sidecar_len(source_path: &Path) -> u64 {
    let mut wal = source_path.as_os_str().to_os_string();
    wal.push("-wal");
    fs::metadata(PathBuf::from(wal))
        .map(|m| m.len())
        .unwrap_or(0)
}

/// Best-effort free disk space check using `df -Pk` on Unix (no `unsafe` FFI).
#[cfg(unix)]
fn available_disk_bytes(dir: &Path) -> Option<u64> {
    let output = std::process::Command::new("df")
        .arg("-Pk")
        .arg(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    let data_line = stdout.lines().nth(1)?;
    let cols: Vec<&str> = data_line.split_whitespace().collect();
    // POSIX `df -Pk`: Filesystem 1024-blocks Used Available Capacity Mounted-on
    let avail_kib: u64 = cols.get(3)?.parse().ok()?;
    avail_kib.checked_mul(1024)
}

#[cfg(not(unix))]
fn available_disk_bytes(_dir: &Path) -> Option<u64> {
    None
}

/// RAII owner of a private staging file that deletes it on drop unless published.
struct StagingGuard {
    path: PathBuf,
    keep: bool,
}

impl StagingGuard {
    fn create(dir: &Path) -> Result<Self, DbError> {
        let pid = std::process::id();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let nonce = STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
        let name = format!("{STAGING_PREFIX}{pid}-{ts}-{nonce}.tmp");
        let path = dir.join(name);

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        opts.open(&path).map_err(|err| {
            DbError::new(
                ErrorCode::Internal,
                format!("cannot create backup staging file: {err}"),
            )
        })?;

        Ok(Self { path, keep: false })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn publish_no_overwrite(mut self, target_path: &Path) -> Result<(), DbError> {
        match fs::hard_link(&self.path, target_path) {
            Ok(()) => {
                // Hard link succeeded: target now holds the complete backup.
                // Mark kept before unlinking staging so drop never touches target.
                self.keep = true;
                let _ = fs::remove_file(&self.path);
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(DbError::new(
                ErrorCode::Internal,
                "backup destination already exists; existing file was preserved",
            )),
            Err(err) if is_hard_link_unsupported(&err) => {
                // Fallback for filesystems without hard-link support (e.g. FAT32/exFAT/SMB):
                // `create_new(true)` still atomically guarantees we never overwrite an existing file.
                let mut dst_opts = OpenOptions::new();
                dst_opts.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt as _;
                    dst_opts.mode(0o600);
                }
                let mut dst = dst_opts.open(target_path).map_err(|open_err| {
                    if open_err.kind() == io::ErrorKind::AlreadyExists {
                        DbError::new(
                            ErrorCode::Internal,
                            "backup destination already exists; existing file was preserved",
                        )
                    } else {
                        DbError::new(
                            ErrorCode::Internal,
                            format!("cannot create backup target file: {open_err}"),
                        )
                    }
                })?;
                let mut src = File::open(&self.path).map_err(|open_err| {
                    let _ = fs::remove_file(target_path);
                    DbError::new(
                        ErrorCode::Internal,
                        format!("cannot open staging backup file for publish: {open_err}"),
                    )
                })?;
                if let Err(copy_err) = io::copy(&mut src, &mut dst).and_then(|_| dst.sync_all()) {
                    drop(dst);
                    let _ = fs::remove_file(target_path);
                    return Err(DbError::new(
                        ErrorCode::Internal,
                        format!("failed to publish backup file: {copy_err}"),
                    ));
                }
                self.keep = true;
                let _ = fs::remove_file(&self.path);
                Ok(())
            }
            Err(err) => Err(DbError::new(
                ErrorCode::Internal,
                format!("failed to publish backup file: {err}"),
            )),
        }
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn is_hard_link_unsupported(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::Unsupported {
        return true;
    }
    // Unix EPERM (1), EACCES (13 on DrvFs/FUSE/SMB), ENOSYS (38), or EOPNOTSUPP (95).
    matches!(err.raw_os_error(), Some(1 | 13 | 38 | 95))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn create_wal_db(path: &Path, rows: i64) {
        let conn = Connection::open(path).expect("open sqlite db");
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL, payload TEXT NOT NULL);",
        )
        .expect("create schema");
        let tx = conn.unchecked_transaction().expect("begin tx");
        {
            let mut stmt = tx
                .prepare("INSERT INTO items (id, label, payload) VALUES (?1, ?2, ?3)")
                .expect("prepare");
            for i in 1..=rows {
                stmt.execute(rusqlite::params![i, format!("item-{i}"), "x".repeat(256)])
                    .expect("insert");
            }
        }
        tx.commit().expect("commit");
    }

    #[tokio::test]
    async fn wal_backup_under_concurrent_writes_passes_integrity_check() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_path = dir.path().join("source.db");
        let dst_path = dir.path().join("backup.db");
        create_wal_db(&src_path, 400);

        let writer_path = src_path.clone();
        let stop_writer = Arc::new(AtomicBool::new(false));
        let stop_clone = stop_writer.clone();
        let writer = std::thread::spawn(move || {
            let conn = Connection::open(&writer_path).expect("writer open");
            conn.busy_timeout(Duration::from_secs(5)).expect("busy");
            let mut next_id = 1000_i64;
            while !stop_clone.load(Ordering::Relaxed) && next_id < 1020 {
                let _ = conn.execute(
                    "INSERT INTO items (id, label, payload) VALUES (?1, ?2, ?3)",
                    rusqlite::params![next_id, format!("live-{next_id}"), "live-data"],
                );
                next_id += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let progress_events = Arc::new(Mutex::new(Vec::new()));
        let progress_clone = progress_events.clone();
        let cancelled = Arc::new(AtomicBool::new(false));

        let outcome = run_sqlite_backup(src_path.clone(), dst_path.clone(), cancelled, move |p| {
            if let Ok(mut guard) = progress_clone.lock() {
                guard.push(p);
            }
        })
        .await
        .expect("backup succeeds");

        stop_writer.store(true, Ordering::Relaxed);
        writer.join().expect("writer join");

        assert!(outcome.bytes_written > 0);
        assert!(outcome.total_pages > 0);
        assert!(dst_path.exists());
        assert!(!progress_events.lock().expect("lock").is_empty());

        // Reopen backup read-only and verify integrity_check and baseline rows.
        let check_conn = Connection::open_with_flags(&dst_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open backup");
        let integrity: String = check_conn
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .expect("integrity_check");
        assert_eq!(integrity, "ok");

        let count: i64 = check_conn
            .query_row("SELECT COUNT(*) FROM items WHERE id <= 400", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(count, 400);

        // No leftover staging files remain.
        assert_eq!(remove_stale_backups(dir.path()), 0);
    }

    #[tokio::test]
    async fn backup_never_overwrites_existing_destination() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_path = dir.path().join("source.db");
        let dst_path = dir.path().join("existing.db");
        create_wal_db(&src_path, 10);
        fs::write(&dst_path, b"precious-existing-data").expect("seed existing");

        let err = run_sqlite_backup(
            src_path,
            dst_path.clone(),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .await
        .expect_err("must reject existing target");

        assert_eq!(err.code, ErrorCode::Internal);
        assert_eq!(
            fs::read(&dst_path).expect("read existing"),
            b"precious-existing-data"
        );
        assert_eq!(remove_stale_backups(dir.path()), 0);
    }

    #[tokio::test]
    async fn cancelled_backup_leaves_no_target_or_staging_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_path = dir.path().join("source.db");
        let dst_path = dir.path().join("cancelled.db");
        create_wal_db(&src_path, 200);

        let cancelled = Arc::new(AtomicBool::new(true));
        let err = run_sqlite_backup(src_path, dst_path.clone(), cancelled, |_| {})
            .await
            .expect_err("must cancel");

        assert_eq!(err.code, ErrorCode::Cancelled);
        assert!(!dst_path.exists());
        assert_eq!(remove_stale_backups(dir.path()), 0);
    }
}
