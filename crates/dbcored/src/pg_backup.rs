//! PostgreSQL logical backup (`pg_dump`) and restore (`pg_restore`) jobs.
//!
//! Safety guarantees:
//! - Credentials are written only to an ephemeral `0600` `PGPASSFILE` under
//!   `<globalStoragePath>/pgpass/` with RAII zeroing/deletion and startup sweep
//!   (never CLI arguments or `PGPASSWORD`).
//! - SSH tunnels preserve TLS SNI and `verify-full` hostname verification via
//!   `PGHOST=<real-host>` + `PGHOSTADDR=<tunnel-ip>` + `PGPORT=<tunnel-port>`.
//! - `pg_dump -Fc` writes to a sibling staging file and publishes atomically
//!   without overwriting an existing destination only on exit code 0.
//! - Child processes run with `kill_on_drop(true)` and are killed + reaped on
//!   cancellation; stderr capture is bounded to 64 KiB and redacted.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use dbcore_domain::{NetworkConfig, SecretString, TlsMode};
use dbcore_protocol::{ErrorCode, JobEvent, JobKind, QueryError};
use secrecy::ExposeSecret as _;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;
use uuid::Uuid;

use crate::jobs::{ActiveJob, ProgressThrottle};

const MAX_STDERR_BYTES: usize = 64 * 1024;
const PGPASS_PREFIX: &str = "quarry-pgpass-";
const PGDUMP_STAGING_PREFIX: &str = ".quarry-pgdump-";
const PROGRESS_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Parameters for a PostgreSQL backup (`pg_dump`) job.
#[derive(Debug)]
pub struct PgDumpRequest {
    pub config: NetworkConfig,
    pub secret: Option<SecretString>,
    pub target_path: PathBuf,
    pub pgpass_dir: PathBuf,
    /// Keeps an active SSH tunnel alive for the duration of the job.
    pub _tunnel: Option<dbcore_tunnel::Tunnel>,
}

/// Parameters for a PostgreSQL restore (`pg_restore`) job.
#[derive(Debug)]
pub struct PgRestoreRequest {
    pub config: NetworkConfig,
    pub secret: Option<SecretString>,
    pub source_path: PathBuf,
    pub pgpass_dir: PathBuf,
    /// Keeps an active SSH tunnel alive for the duration of the job.
    pub _tunnel: Option<dbcore_tunnel::Tunnel>,
}

/// Removes stale `quarry-pgpass-*.conf` files left behind by crashed cores.
pub fn remove_stale_pgpass(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(PGPASS_PREFIX)
            && name.ends_with(".conf")
            && fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// Runs `pg_dump -Fc` as an async job with throttled byte progress and cancellation.
pub async fn run_pg_dump_job<F>(req: PgDumpRequest, active_job: ActiveJob, emit: F)
where
    F: Fn(JobEvent) + Send + Sync + 'static,
{
    emit(JobEvent::Started {
        job_kind: JobKind::Backup,
        message: Some("Starting PostgreSQL logical backup (pg_dump)…".into()),
    });

    match execute_pg_dump(req, &active_job, &emit).await {
        Ok((target_path, bytes_written)) => {
            emit(JobEvent::Finished {
                rows_processed: None,
                bytes_written: Some(bytes_written),
                target_path: Some(target_path.to_string_lossy().into_owned()),
                message: Some(format!("PostgreSQL backup saved ({bytes_written} bytes)")),
            });
        }
        Err(PgJobFailure::Cancelled) => {
            emit(JobEvent::Cancelled {
                message: Some("PostgreSQL backup cancelled".into()),
            });
        }
        Err(PgJobFailure::Error(error)) => {
            emit(JobEvent::Failed { error });
        }
    }
}

/// Runs `pg_restore --single-transaction --exit-on-error` as an async job.
pub async fn run_pg_restore_job<F>(req: PgRestoreRequest, active_job: ActiveJob, emit: F)
where
    F: Fn(JobEvent) + Send + Sync + 'static,
{
    emit(JobEvent::Started {
        job_kind: JobKind::Restore,
        message: Some("Starting PostgreSQL restore (pg_restore)…".into()),
    });

    match execute_pg_restore(req, &active_job, &emit).await {
        Ok(()) => {
            emit(JobEvent::Finished {
                rows_processed: None,
                bytes_written: None,
                target_path: None,
                message: Some("PostgreSQL restore completed".into()),
            });
        }
        Err(PgJobFailure::Cancelled) => {
            emit(JobEvent::Cancelled {
                message: Some("PostgreSQL restore cancelled".into()),
            });
        }
        Err(PgJobFailure::Error(error)) => {
            emit(JobEvent::Failed { error });
        }
    }
}

enum PgJobFailure {
    Cancelled,
    Error(QueryError),
}

async fn execute_pg_dump<F>(
    req: PgDumpRequest,
    active_job: &ActiveJob,
    emit: &F,
) -> Result<(PathBuf, u64), PgJobFailure>
where
    F: Fn(JobEvent),
{
    validate_clean_absolute_path(&req.target_path, "backup target path")
        .map_err(PgJobFailure::Error)?;
    let target_parent = req
        .target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| PgJobFailure::Error(io_err("backup target path has no parent directory")))?;
    if !target_parent.is_dir() {
        return Err(PgJobFailure::Error(io_err(
            "backup destination directory does not exist",
        )));
    }
    if req.target_path.exists() {
        return Err(PgJobFailure::Error(io_err(
            "backup destination already exists; choose a new file path to avoid overwriting",
        )));
    }

    let compression_arg = detect_pg_dump_compression().await?;

    if active_job.is_cancelled() {
        return Err(PgJobFailure::Cancelled);
    }

    let pgpass = create_pgpass_if_needed(&req.pgpass_dir, &req.config, req.secret.as_ref())
        .map_err(PgJobFailure::Error)?;
    let staging = DumpStagingGuard::create(target_parent).map_err(PgJobFailure::Error)?;

    let mut cmd = Command::new("pg_dump");
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .arg("-Fc")
        .arg(&compression_arg)
        .arg("--no-password")
        .arg("-f")
        .arg(staging.path());
    apply_pg_env(
        &mut cmd,
        &req.config,
        pgpass.as_ref().map(PgPassGuard::path),
    );

    let mut child = cmd.spawn().map_err(|err| {
        PgJobFailure::Error(io_err(format!(
            "failed to launch pg_dump (install PostgreSQL client tools and ensure pg_dump is on PATH): {err}"
        )))
    })?;

    let stderr_handle = child.stderr.take().map(spawn_bounded_stderr_reader);
    let cancel_notify = active_job.cancel_notify();
    let mut throttle = ProgressThrottle::default();
    let mut ticker = tokio::time::interval(PROGRESS_POLL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let status = loop {
        tokio::select! {
            biased;
            () = cancel_notify.notified(), if !active_job.is_cancelled() => {}
            _ = async {}, if active_job.is_cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(PgJobFailure::Cancelled);
            }
            wait_res = child.wait() => {
                break wait_res.map_err(|err| PgJobFailure::Error(io_err(format!("pg_dump process error: {err}"))))?;
            }
            _ = ticker.tick() => {
                if active_job.is_cancelled() {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(PgJobFailure::Cancelled);
                }
                let bytes = fs::metadata(staging.path()).map(|m| m.len()).unwrap_or(0);
                if throttle.should_emit(false) {
                    emit(JobEvent::Progress {
                        completed: bytes,
                        total: None,
                        unit: "bytes".into(),
                        message: Some(format!("Dumping PostgreSQL database ({bytes} bytes written)…")),
                    });
                }
            }
        }
    };

    let stderr_text = collect_stderr(stderr_handle, req.secret.as_ref()).await;
    if active_job.is_cancelled() {
        return Err(PgJobFailure::Cancelled);
    }
    if !status.success() {
        let code_info = status.code().map_or_else(
            || "terminated by signal".into(),
            |c| format!("exit code {c}"),
        );
        let detail = if stderr_text.is_empty() {
            format!("pg_dump failed ({code_info})")
        } else {
            format!("pg_dump failed ({code_info}): {stderr_text}")
        };
        return Err(PgJobFailure::Error(QueryError {
            code: ErrorCode::SqlError,
            message: detail,
            sqlstate: None,
            position: None,
        }));
    }

    let bytes_written = fs::metadata(staging.path())
        .map_err(|err| PgJobFailure::Error(io_err(format!("cannot stat staging dump: {err}"))))?
        .len();
    staging
        .publish_no_overwrite(&req.target_path)
        .map_err(PgJobFailure::Error)?;

    Ok((req.target_path, bytes_written))
}

async fn execute_pg_restore<F>(
    req: PgRestoreRequest,
    active_job: &ActiveJob,
    emit: &F,
) -> Result<(), PgJobFailure>
where
    F: Fn(JobEvent),
{
    if req.config.read_only {
        return Err(PgJobFailure::Error(QueryError {
            code: ErrorCode::InvalidParams,
            message: "cannot restore into a read-only connection profile".into(),
            sqlstate: None,
            position: None,
        }));
    }
    validate_clean_absolute_path(&req.source_path, "restore source path")
        .map_err(PgJobFailure::Error)?;
    let meta = fs::metadata(&req.source_path).map_err(|err| {
        PgJobFailure::Error(io_err(format!("cannot read restore archive file: {err}")))
    })?;
    if !meta.is_file() {
        return Err(PgJobFailure::Error(io_err(
            "restore source path is not a regular file",
        )));
    }

    verify_pg_binary("pg_restore").await?;

    if active_job.is_cancelled() {
        return Err(PgJobFailure::Cancelled);
    }

    let pgpass = create_pgpass_if_needed(&req.pgpass_dir, &req.config, req.secret.as_ref())
        .map_err(PgJobFailure::Error)?;

    let mut cmd = Command::new("pg_restore");
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .arg("--single-transaction")
        .arg("--exit-on-error")
        .arg("--no-password");
    if let Some(db) = req.config.database.as_deref().filter(|d| !d.is_empty()) {
        cmd.arg("-d").arg(db);
    }
    cmd.arg(&req.source_path);
    apply_pg_env(
        &mut cmd,
        &req.config,
        pgpass.as_ref().map(PgPassGuard::path),
    );

    let mut child = cmd.spawn().map_err(|err| {
        PgJobFailure::Error(io_err(format!(
            "failed to launch pg_restore (install PostgreSQL client tools and ensure pg_restore is on PATH): {err}"
        )))
    })?;

    let stderr_handle = child.stderr.take().map(spawn_bounded_stderr_reader);
    let cancel_notify = active_job.cancel_notify();
    let mut throttle = ProgressThrottle::default();
    let mut ticker = tokio::time::interval(PROGRESS_POLL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut ticks: u64 = 0;

    let status = loop {
        tokio::select! {
            biased;
            () = cancel_notify.notified(), if !active_job.is_cancelled() => {}
            _ = async {}, if active_job.is_cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(PgJobFailure::Cancelled);
            }
            wait_res = child.wait() => {
                break wait_res.map_err(|err| PgJobFailure::Error(io_err(format!("pg_restore process error: {err}"))))?;
            }
            _ = ticker.tick() => {
                if active_job.is_cancelled() {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(PgJobFailure::Cancelled);
                }
                ticks += 1;
                if throttle.should_emit(false) {
                    emit(JobEvent::Progress {
                        completed: ticks,
                        total: None,
                        unit: "steps".into(),
                        message: Some("Restoring PostgreSQL archive in a single transaction…".into()),
                    });
                }
            }
        }
    };

    let stderr_text = collect_stderr(stderr_handle, req.secret.as_ref()).await;
    if active_job.is_cancelled() {
        return Err(PgJobFailure::Cancelled);
    }
    if !status.success() {
        let code_info = status.code().map_or_else(
            || "terminated by signal".into(),
            |c| format!("exit code {c}"),
        );
        let detail = if stderr_text.is_empty() {
            format!(
                "pg_restore failed ({code_info}); single-transaction restore was rolled back where supported"
            )
        } else {
            format!(
                "pg_restore failed ({code_info}); single-transaction restore was rolled back where supported: {stderr_text}"
            )
        };
        return Err(PgJobFailure::Error(QueryError {
            code: ErrorCode::SqlError,
            message: detail,
            sqlstate: None,
            position: None,
        }));
    }

    Ok(())
}

/// Checks that `pg_dump` is installed and selects `--compress=zstd:1` on PG 16+
/// (when zstd support is advertised) or `-Z 1` fallback on older builds.
async fn detect_pg_dump_compression() -> Result<String, PgJobFailure> {
    let version_text = verify_pg_binary("pg_dump").await?;
    let major = parse_pg_major_version(&version_text);
    if major >= Some(16) {
        let help = Command::new("pg_dump")
            .arg("--help")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .await
            .ok();
        if let Some(out) = help {
            let text = String::from_utf8_lossy(&out.stdout);
            if text.contains("zstd") {
                return Ok("--compress=zstd:1".into());
            }
        }
    }
    Ok("-Z1".into())
}

async fn verify_pg_binary(binary: &str) -> Result<String, PgJobFailure> {
    let output = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|err| {
            PgJobFailure::Error(io_err(format!(
                "'{binary}' was not found on PATH ({err}). Install PostgreSQL client tools to use PostgreSQL backup and restore."
            )))
        })?;
    if !output.status.success() {
        return Err(PgJobFailure::Error(io_err(format!(
            "'{binary} --version' failed; verify your PostgreSQL client tools installation"
        ))));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Parses the major version number from `pg_dump (PostgreSQL) 16.4` or `18.6`.
pub fn parse_pg_major_version(version_output: &str) -> Option<u32> {
    for token in version_output.split_whitespace().rev() {
        let major_part = token.split('.').next()?;
        if let Ok(major) = major_part.parse::<u32>()
            && major >= 9
        {
            return Some(major);
        }
    }
    None
}

/// Builds the libpq environment variables for a `NetworkConfig` (direct or SSH-tunneled).
pub fn build_pg_env_pairs(
    config: &NetworkConfig,
    pgpass_path: Option<&Path>,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    let real_host = config.host.trim_matches(['[', ']']);
    env.push(("PGHOST".into(), real_host.to_owned()));

    if let Some(forward) = config.forward_address {
        // Tunnel mode: keep PGHOST as the logical hostname for TLS SNI / verify-full,
        // and direct libpq TCP sockets to the local tunnel address.
        env.push(("PGHOSTADDR".into(), forward.ip().to_string()));
        env.push(("PGPORT".into(), forward.port().to_string()));
    } else {
        env.push(("PGPORT".into(), config.port.to_string()));
    }

    if let Some(db) = config.database.as_deref().filter(|d| !d.is_empty()) {
        env.push(("PGDATABASE".into(), db.to_owned()));
    }
    if !config.user.is_empty() {
        env.push(("PGUSER".into(), config.user.clone()));
    }
    env.push(("PGAPPNAME".into(), "Quarry".into()));

    let sslmode = match config.tls.mode {
        TlsMode::Disable => "disable",
        TlsMode::Prefer => "prefer",
        TlsMode::Require => "require",
        TlsMode::VerifyCa => "verify-ca",
        TlsMode::VerifyFull => "verify-full",
    };
    env.push(("PGSSLMODE".into(), sslmode.into()));

    if let Some(ca) = &config.tls.ca_file {
        env.push(("PGSSLROOTCERT".into(), ca.to_string_lossy().into_owned()));
    }
    if let Some(cert) = &config.tls.client_cert_file {
        env.push(("PGSSLCERT".into(), cert.to_string_lossy().into_owned()));
    }
    if let Some(key) = &config.tls.client_key_file {
        env.push(("PGSSLKEY".into(), key.to_string_lossy().into_owned()));
    }
    if let Some(path) = pgpass_path {
        env.push(("PGPASSFILE".into(), path.to_string_lossy().into_owned()));
    }
    env
}

fn apply_pg_env(cmd: &mut Command, config: &NetworkConfig, pgpass_path: Option<&Path>) {
    // Explicitly strip any ambient PGPASSWORD so only our ephemeral PGPASSFILE is used.
    cmd.env_remove("PGPASSWORD");
    cmd.env_remove("PGHOSTADDR");
    for (k, v) in build_pg_env_pairs(config, pgpass_path) {
        cmd.env(k, v);
    }
}

fn create_pgpass_if_needed(
    pgpass_dir: &Path,
    config: &NetworkConfig,
    secret: Option<&SecretString>,
) -> Result<Option<PgPassGuard>, QueryError> {
    let Some(secret) = secret else {
        return Ok(None);
    };
    let port = config
        .forward_address
        .map_or(config.port, |addr| addr.port());
    let host = config.host.trim_matches(['[', ']']);
    let guard = PgPassGuard::create(
        pgpass_dir,
        host,
        port,
        config.database.as_deref().unwrap_or("*"),
        &config.user,
        secret.expose_secret(),
    )?;
    Ok(Some(guard))
}

/// Ephemeral `0600` PostgreSQL `.pgpass` file that zeroes and deletes itself on drop.
pub struct PgPassGuard {
    path: PathBuf,
    len: usize,
}

impl PgPassGuard {
    pub fn create(
        dir: &Path,
        host: &str,
        port: u16,
        database: &str,
        user: &str,
        password: &str,
    ) -> Result<Self, QueryError> {
        fs::create_dir_all(dir)
            .map_err(|err| io_err(format!("cannot create pgpass directory: {err}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }

        let name = format!(
            "{PGPASS_PREFIX}{}-{}.conf",
            std::process::id(),
            Uuid::new_v4()
        );
        let path = dir.join(name);

        let line = format!(
            "{}:{}:{}:{}:{}\n",
            escape_pgpass_field(if host.is_empty() { "*" } else { host }),
            port,
            escape_pgpass_field(if database.is_empty() { "*" } else { database }),
            escape_pgpass_field(if user.is_empty() { "*" } else { user }),
            escape_pgpass_field(password),
        );

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&path)
            .map_err(|err| io_err(format!("cannot create ephemeral pgpass file: {err}")))?;
        file.write_all(line.as_bytes())
            .and_then(|()| file.flush())
            .map_err(|err| {
                let _ = fs::remove_file(&path);
                io_err(format!("cannot write ephemeral pgpass file: {err}"))
            })?;

        Ok(Self {
            path,
            len: line.len(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PgPassGuard {
    fn drop(&mut self) {
        if let Ok(mut file) = OpenOptions::new().write(true).open(&self.path) {
            let zeros = vec![0_u8; self.len];
            let _ = file.write_all(&zeros);
            let _ = file.flush();
        }
        let _ = fs::remove_file(&self.path);
    }
}

/// Escapes `\` and `:` per libpq `.pgpass` syntax.
pub fn escape_pgpass_field(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch == '\\' || ch == ':' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn spawn_bounded_stderr_reader(
    mut stderr: tokio::process::ChildStderr,
) -> tokio::task::JoinHandle<Vec<u8>> {
    tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf.len() < MAX_STDERR_BYTES {
                        let remain = MAX_STDERR_BYTES - buf.len();
                        buf.extend_from_slice(&chunk[..n.min(remain)]);
                    }
                    // Continue draining pipe even past cap so child never blocks on SIGPIPE/full pipe.
                }
            }
        }
        buf
    })
}

async fn collect_stderr(
    handle: Option<tokio::task::JoinHandle<Vec<u8>>>,
    secret: Option<&SecretString>,
) -> String {
    let raw = match handle {
        Some(h) => h.await.unwrap_or_default(),
        None => Vec::new(),
    };
    let text = String::from_utf8_lossy(&raw).trim().to_owned();
    redact_secret(&text, secret.map(SecretString::expose_secret))
}

/// Redacts secret occurrences from captured CLI stderr text.
pub fn redact_secret(text: &str, secret: Option<&str>) -> String {
    match secret {
        Some(s) if !s.is_empty() => text.replace(s, "[REDACTED]"),
        _ => text.to_owned(),
    }
}

struct DumpStagingGuard {
    path: PathBuf,
    keep: bool,
}

impl DumpStagingGuard {
    fn create(dir: &Path) -> Result<Self, QueryError> {
        let name = format!(
            "{PGDUMP_STAGING_PREFIX}{}-{}.tmp",
            std::process::id(),
            Uuid::new_v4()
        );
        let path = dir.join(name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        opts.open(&path)
            .map_err(|err| io_err(format!("cannot create backup staging file: {err}")))?;
        Ok(Self { path, keep: false })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn publish_no_overwrite(mut self, target_path: &Path) -> Result<(), QueryError> {
        match fs::hard_link(&self.path, target_path) {
            Ok(()) => {
                self.keep = true;
                let _ = fs::remove_file(&self.path);
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(io_err(
                "backup destination already exists; existing file was preserved",
            )),
            Err(err)
                if err.kind() == io::ErrorKind::Unsupported
                    || matches!(err.raw_os_error(), Some(1 | 38 | 95)) =>
            {
                let mut dst_opts = OpenOptions::new();
                dst_opts.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt as _;
                    dst_opts.mode(0o600);
                }
                let mut dst = dst_opts.open(target_path).map_err(|open_err| {
                    if open_err.kind() == io::ErrorKind::AlreadyExists {
                        io_err("backup destination already exists; existing file was preserved")
                    } else {
                        io_err(format!("cannot create backup target file: {open_err}"))
                    }
                })?;
                let mut src = File::open(&self.path).map_err(|open_err| {
                    let _ = fs::remove_file(target_path);
                    io_err(format!("cannot open staging dump: {open_err}"))
                })?;
                if let Err(copy_err) = io::copy(&mut src, &mut dst).and_then(|_| dst.sync_all()) {
                    drop(dst);
                    let _ = fs::remove_file(target_path);
                    return Err(io_err(format!("failed to publish backup file: {copy_err}")));
                }
                self.keep = true;
                let _ = fs::remove_file(&self.path);
                Ok(())
            }
            Err(err) => Err(io_err(format!("failed to publish backup file: {err}"))),
        }
    }
}

impl Drop for DumpStagingGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn validate_clean_absolute_path(path: &Path, label: &str) -> Result<(), QueryError> {
    if path.as_os_str().is_empty() {
        return Err(io_err(format!("{label} is empty")));
    }
    if !path.is_absolute() {
        return Err(io_err(format!("{label} must be an absolute path")));
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(io_err(format!("{label} must not contain '..' components")));
        }
    }
    Ok(())
}

fn io_err(message: impl Into<String>) -> QueryError {
    QueryError {
        code: ErrorCode::Internal,
        message: message.into(),
        sqlstate: None,
        position: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbcore_domain::TlsConfig;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[test]
    fn pgpass_guard_enforces_0600_escapes_fields_and_cleans_up_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pgpass_dir = dir.path().join("pgpass");
        let path = {
            let guard = PgPassGuard::create(
                &pgpass_dir,
                "db.example.com",
                5432,
                "app:db",
                "alice",
                r"p@ss:w\rd",
            )
            .expect("create pgpass");

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = fs::metadata(guard.path())
                    .expect("stat")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600);
            }

            let content = fs::read_to_string(guard.path()).expect("read");
            assert_eq!(
                content,
                "db.example.com:5432:app\\:db:alice:p@ss\\:w\\\\rd\n"
            );
            guard.path().to_path_buf()
        };
        assert!(!path.exists(), "pgpass file must be removed on drop");
    }

    #[test]
    fn ssh_tunneled_env_preserves_pghost_for_verify_full_and_sets_pghostaddr() {
        let config = NetworkConfig {
            host: "prod-pg.internal".into(),
            port: 5432,
            database: Some("orders".into()),
            user: "readonly".into(),
            tls: TlsConfig {
                mode: TlsMode::VerifyFull,
                ca_file: Some(PathBuf::from("/etc/ssl/ca.pem")),
                client_cert_file: None,
                client_key_file: None,
            },
            read_only: false,
            forward_address: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 41234)),
        };

        let pairs: std::collections::HashMap<String, String> =
            build_pg_env_pairs(&config, Some(Path::new("/tmp/pgpass.conf")))
                .into_iter()
                .collect();

        assert_eq!(
            pairs.get("PGHOST").map(String::as_str),
            Some("prod-pg.internal")
        );
        assert_eq!(
            pairs.get("PGHOSTADDR").map(String::as_str),
            Some("127.0.0.1")
        );
        assert_eq!(pairs.get("PGPORT").map(String::as_str), Some("41234"));
        assert_eq!(
            pairs.get("PGSSLMODE").map(String::as_str),
            Some("verify-full")
        );
        assert_eq!(
            pairs.get("PGSSLROOTCERT").map(String::as_str),
            Some("/etc/ssl/ca.pem")
        );
        assert_eq!(pairs.get("PGAPPNAME").map(String::as_str), Some("Quarry"));
        assert!(!pairs.contains_key("PGPASSWORD"));
    }

    #[test]
    fn parses_pg_dump_major_versions_and_redacts_secrets() {
        assert_eq!(
            parse_pg_major_version("pg_dump (PostgreSQL) 18.6"),
            Some(18)
        );
        assert_eq!(
            parse_pg_major_version("pg_dump (PostgreSQL) 16.4 (Debian 16.4-1)"),
            Some(16)
        );
        assert_eq!(
            parse_pg_major_version("pg_dump (PostgreSQL) 15.8"),
            Some(15)
        );
        assert_eq!(
            redact_secret("auth failed for s3cr3t!", Some("s3cr3t!")),
            "auth failed for [REDACTED]"
        );
    }
}
