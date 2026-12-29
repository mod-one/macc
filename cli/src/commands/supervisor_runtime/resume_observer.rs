//! A preview can take longer than a watchdog interval. Keep at most one
//! outstanding scan, including across monitor retries. Launch still validates
//! synchronously against the current checkpoint.
use macc_core::Result;
use tokio::task::JoinSet;

#[derive(Default)]
pub(super) struct Observer {
    jobs: JoinSet<Result<()>>,
}

impl Observer {
    pub(super) fn tick(&mut self, scan: impl FnOnce() -> Result<()> + Send + 'static) {
        match self.jobs.try_join_next() {
            Some(Ok(Err(error))) => {
                tracing::warn!(%error, "Supervisor execution tracking requires inspection")
            }
            Some(Err(error)) => tracing::warn!(%error, "Supervisor execution observer stopped"),
            _ => {}
        }
        if self.jobs.is_empty() {
            self.jobs.spawn_blocking(scan);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::supervisor_runtime::watchdog;
    use std::{sync::mpsc, time::Duration};

    #[tokio::test(flavor = "current_thread")]
    async fn watchdog_continues_during_one_slow_preview() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = macc_core::ProjectPaths::from_root(tmp.path());
        let mut observer = Observer::default();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, stalled) = mpsc::channel();
        observer.tick(move || {
            started.send(()).unwrap();
            stalled.recv_timeout(Duration::from_secs(12)).unwrap();
            Ok(())
        });
        ready.await.unwrap();
        let mut previous = None;
        for _ in 0..3 {
            observer.tick(|| panic!("overlapping resume scan"));
            assert_eq!(observer.jobs.len(), 1);
            assert!(!watchdog::inspect(&paths, None, 30, &mut previous).unwrap());
            tokio::task::yield_now().await;
        }
        release.send(()).unwrap();
        observer.jobs.join_next().await.unwrap().unwrap().unwrap();
        observer.tick(|| Ok(()));
        observer.jobs.join_next().await.unwrap().unwrap().unwrap();
    }
}
