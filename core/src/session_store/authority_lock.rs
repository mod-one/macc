//! The kernel lock is authoritative. The adjacent observation is diagnostic only.
use super::{legacy_path, Result};
use crate::{fs_lock::AdvisoryLock, MaccError};
use std::{
    path::Path,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub(crate) struct AuthorityGuard {
    _lock: AdvisoryLock,
    observation: String,
    owner: std::path::PathBuf,
    acquired: Instant,
}
impl Drop for AuthorityGuard {
    fn drop(&mut self) {
        let held = self.acquired.elapsed();
        if held >= Duration::from_secs(2) {
            observe(
                &self.owner.with_extension("slow"),
                &format!("{} held_ms={}", self.observation, held.as_millis()),
            );
        }
    }
}

#[track_caller]
pub(crate) fn lock(root: &Path) -> Result<AuthorityGuard> {
    lock_with_timeout(root, Duration::from_secs(8))
}

#[track_caller]
pub(super) fn lock_with_timeout(root: &Path, timeout: Duration) -> Result<AuthorityGuard> {
    acquire(root, timeout, &std::panic::Location::caller().to_string())
}

pub(super) fn checkpoint_lock(root: &Path, operation: &str) -> Result<AuthorityGuard> {
    // Retry acquisition only. Never replay a partially executed transaction.
    for seconds in [8, 16] {
        match acquire(root, Duration::from_secs(seconds), operation) {
            Err(MaccError::Io { source, .. }) if source.kind() == std::io::ErrorKind::TimedOut => {
                observe(
                    &legacy_path(root).with_extension("json.lock.wait"),
                    &source.to_string(),
                );
            }
            result => return result,
        }
    }
    acquire(root, Duration::from_secs(32), operation)
}

fn acquire(root: &Path, timeout: Duration, operation: &str) -> Result<AuthorityGuard> {
    let path = legacy_path(root).with_extension("json.lock");
    let owner = path.with_extension("lock.owner");
    let guard = AdvisoryLock::acquire_with_retry(&path, timeout, Duration::from_millis(50), "session store authority")
        .map_err(|err| match err {
            MaccError::Io {path, action, source} if source.kind() == std::io::ErrorKind::TimedOut => {
                let info = owner.symlink_metadata().ok().filter(|m| m.is_file() && m.len()<=1024)
                    .and_then(|_|std::fs::read_to_string(&owner).ok()).unwrap_or_else(|| "unknown".into());
                MaccError::Io {path, action, source: std::io::Error::new(source.kind(),
                    format!("MACC_SESSION_AUTHORITY_BUSY: {source}; waiting operation={operation}, last observed owner={info}"))}
            }
            other => other,
        })?;
    let acquired = Instant::now();
    let info = format!(
        "pid={} operation={} acquired_at={}",
        std::process::id(),
        operation,
        chrono::Utc::now().to_rfc3339()
    );
    observe(&owner, &info);
    Ok(AuthorityGuard {
        _lock: guard,
        acquired,
        observation: info,
        owner,
    })
}

// Do not write to stderr: some protocol clients combine it with JSON stdout.
fn observe(owner: &Path, info: &str) {
    // Avoid a durable sync on the heartbeat path or writing through a symlink.
    if let Some(parent) = owner.parent() {
        if let Ok(mut temp) = tempfile::NamedTempFile::new_in(parent) {
            use std::io::Write;
            if temp.write_all(info.as_bytes()).is_ok() {
                let _ = temp.persist(owner);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn busy_reports_holder_without_stealing_and_releases_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let guard = checkpoint_lock(root, "checkout-test").unwrap();
        let message = lock_with_timeout(root, Duration::ZERO)
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("MACC_SESSION_AUTHORITY_BUSY") && message.contains("checkout-test"),
            "{message}"
        );
        drop(guard);
        checkpoint_lock(root, "another-operation").unwrap();
    }
}
