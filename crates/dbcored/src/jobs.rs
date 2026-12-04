//! Async job coordinator for import, backup, and restore operations.
//!
//! Enforces concurrency caps (1 active job per profile, 2 globally), provides
//! idempotent cancellation handles, and throttles progress events to at most
//! one notification every 200 ms per job.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use dbcore_protocol::{ErrorCode, rpc_codes};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::rpc::RpcError;

/// Maximum active background jobs per connection profile.
pub const MAX_JOBS_PER_PROFILE: usize = 1;
/// Maximum active background jobs across the entire core process.
pub const MAX_JOBS_GLOBAL: usize = 2;
/// Minimum interval between consecutive `db/jobEvent` progress notifications per job.
pub const PROGRESS_THROTTLE: Duration = Duration::from_millis(200);

#[derive(Debug)]
struct JobEntry {
    profile_id: String,
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

/// Coordinates long-running jobs so backups/imports never saturate the core.
#[derive(Debug, Default)]
pub struct JobManager {
    active: Mutex<HashMap<String, JobEntry>>,
    drained: Notify,
}

impl JobManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserves a job slot for `profile_id`, enforcing per-profile and global caps.
    pub fn start(self: &Arc<Self>, profile_id: String) -> Result<ActiveJob, RpcError> {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        let for_profile = active
            .values()
            .filter(|entry| entry.profile_id == profile_id)
            .count();
        if for_profile >= MAX_JOBS_PER_PROFILE {
            return Err(RpcError::new(
                rpc_codes::SERVER_ERROR,
                ErrorCode::InvalidParams,
                "another backup, restore, or import job is already running for this connection; wait for it to finish or cancel it first",
            ));
        }
        if active.len() >= MAX_JOBS_GLOBAL {
            return Err(RpcError::new(
                rpc_codes::SERVER_ERROR,
                ErrorCode::InvalidParams,
                format!(
                    "at most {MAX_JOBS_GLOBAL} background jobs can run at the same time; wait for an active job to finish or cancel one first"
                ),
            ));
        }

        let job_id = Uuid::new_v4().to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());
        active.insert(
            job_id.clone(),
            JobEntry {
                profile_id,
                cancelled: cancelled.clone(),
                notify: notify.clone(),
            },
        );

        Ok(ActiveJob {
            job_id,
            cancelled,
            notify,
            manager: Arc::clone(self),
        })
    }

    /// Signals cancellation for `job_id`. Safe and idempotent if the job is
    /// already finished or unknown.
    pub fn cancel(&self, job_id: &str) -> bool {
        let active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = active.get(job_id) {
            entry.cancelled.store(true, Ordering::SeqCst);
            entry.notify.notify_waiters();
            true
        } else {
            false
        }
    }

    /// Signals cancellation for every active job (used during core shutdown).
    pub fn cancel_all(&self) {
        let active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        for entry in active.values() {
            entry.cancelled.store(true, Ordering::SeqCst);
            entry.notify.notify_waiters();
        }
    }

    /// Cancels every active job and waits up to `timeout` for them to release
    /// their slots (killing child processes and dropping staging/pgpass guards).
    pub async fn cancel_and_wait(&self, timeout: Duration) {
        self.cancel_all();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.drained.notified();
            {
                let active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
                if active.is_empty() {
                    return;
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return;
            }
        }
    }

    fn release(&self, job_id: &str) {
        let is_empty = {
            let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
            active.remove(job_id);
            active.is_empty()
        };
        if is_empty {
            self.drained.notify_waiters();
        }
    }
}

/// RAII lease on an active job slot. Dropping releases the slot immediately.
#[derive(Debug)]
pub struct ActiveJob {
    job_id: String,
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
    manager: Arc<JobManager>,
}

impl ActiveJob {
    pub fn id(&self) -> &str {
        &self.job_id
    }

    #[cfg(feature = "sqlite")]
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn cancel_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }
}

impl Drop for ActiveJob {
    fn drop(&mut self) {
        self.manager.release(&self.job_id);
    }
}

/// Rate-limits progress notifications for a single job.
#[derive(Debug)]
pub struct ProgressThrottle {
    last_sent: Option<Instant>,
    interval: Duration,
}

impl ProgressThrottle {
    pub fn new(interval: Duration) -> Self {
        Self {
            last_sent: None,
            interval,
        }
    }

    /// Returns `true` if a progress event should be emitted now.
    pub fn should_emit(&mut self, force: bool) -> bool {
        let now = Instant::now();
        if force {
            self.last_sent = Some(now);
            return true;
        }
        match self.last_sent {
            None => {
                self.last_sent = Some(now);
                true
            }
            Some(prev) if now.duration_since(prev) >= self.interval => {
                self.last_sent = Some(now);
                true
            }
            Some(_) => false,
        }
    }
}

impl Default for ProgressThrottle {
    fn default() -> Self {
        Self::new(PROGRESS_THROTTLE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_per_profile_and_global_concurrency_caps() {
        let manager = Arc::new(JobManager::new());

        let job1 = manager.start("prof-a".into()).expect("job 1 starts");
        // Same profile rejected while job1 is live.
        assert!(manager.start("prof-a".into()).is_err());

        // Different profile allowed up to global cap (2).
        let job2 = manager.start("prof-b".into()).expect("job 2 starts");
        // Third concurrent job rejected globally.
        assert!(manager.start("prof-c".into()).is_err());

        // Dropping job1 frees both the profile slot and a global slot.
        drop(job1);
        let job3 = manager.start("prof-a".into()).expect("job 3 starts");
        assert!(manager.start("prof-c".into()).is_err());

        drop(job2);
        drop(job3);
        let _job4 = manager.start("prof-c".into()).expect("job 4 starts");
    }

    #[test]
    fn cancel_is_idempotent() {
        let manager = Arc::new(JobManager::new());
        let job = manager.start("prof-a".into()).expect("starts");
        assert!(!job.is_cancelled());
        assert!(manager.cancel(job.id()));
        assert!(job.is_cancelled());
        // Repeated cancel on active or unknown job never panics.
        assert!(manager.cancel(job.id()));
        assert!(!manager.cancel("nonexistent-job"));
    }

    #[test]
    fn progress_throttle_coalesces_bursts() {
        let mut throttle = ProgressThrottle::new(Duration::from_millis(50));
        assert!(throttle.should_emit(false));
        assert!(!throttle.should_emit(false));
        assert!(throttle.should_emit(true));
        std::thread::sleep(Duration::from_millis(60));
        assert!(throttle.should_emit(false));
    }

    #[tokio::test]
    async fn cancel_and_wait_waits_for_active_jobs_to_drop() {
        let manager = Arc::new(JobManager::new());
        let job = manager.start("prof-a".into()).expect("starts");
        let cancel_notify = job.cancel_notify();
        let cleaned = Arc::new(AtomicBool::new(false));
        let cleaned_clone = Arc::clone(&cleaned);

        tokio::spawn(async move {
            if !job.is_cancelled() {
                cancel_notify.notified().await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            cleaned_clone.store(true, Ordering::SeqCst);
            drop(job);
        });

        manager.cancel_and_wait(Duration::from_secs(1)).await;
        assert!(
            cleaned.load(Ordering::SeqCst),
            "shutdown wait must observe job teardown before returning"
        );
    }
}
