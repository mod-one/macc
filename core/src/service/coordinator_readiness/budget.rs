use crate::{
    coordinator::tick_progress,
    coordinator_storage::CoordinatorRun,
    service::{coordinator::ManagedLaunch, coordinator_readiness},
    ProjectPaths, Result,
};
use std::time::Duration;
use tick_progress::recovery::{Step, MAX_WINDOWS};

/// Extend only for new work on selected tasks. Preserve a monotonic hard
/// deadline even if the wall clock changes or the engine enters another stage.
/// Milestones cannot satisfy the dispatch checks in `resumed`.
pub struct RecoveryProgress {
    seen: std::collections::BTreeMap<String, Step>,
    window: Duration,
    deadline: Duration,
    owner: Option<(String, i64, i64, String)>,
    cap: Duration,
}

impl RecoveryProgress {
    pub fn new(window: Duration, preparation: Duration) -> Self {
        Self {
            seen: Default::default(),
            window,
            deadline: window.max(preparation),
            owner: None,
            cap: window.saturating_mul(MAX_WINDOWS).max(preparation),
        }
    }

    pub fn deadline(&self) -> Duration {
        self.deadline
    }

    fn matches(&self, run: &CoordinatorRun) -> bool {
        self.owner.as_ref().is_none_or(|(id, epoch, pid, _)| {
            id == &run.run_id && *epoch == run.epoch && *pid == run.pid
        })
    }

    /// Before readiness, the managed session, live tick and SQLite run are
    /// the only evidence linking a milestone to this launch.
    pub fn sample(
        &mut self,
        paths: &ProjectPaths,
        launch: &ManagedLaunch,
        run: &CoordinatorRun,
        ids: Option<&[String]>,
    ) -> Result<bool> {
        if !self.matches(run) {
            return Ok(false);
        }
        // Terminal runs no longer have a live engine. The caller still
        // requires the launcher's readiness receipt for this exact PID.
        if !matches!(run.status.as_str(), "running" | "draining") {
            return Ok(true);
        }
        let Some(tick) = tick_progress::read(&paths.root)? else {
            return Ok(false);
        };
        if !tick.matches_run(run) || !coordinator_readiness::owns_tick(launch, &tick)? {
            return Ok(false);
        }
        Ok(self.observe(
            launch.started.elapsed(),
            chrono::Utc::now().timestamp_millis(),
            run,
            &tick,
            ids,
        ))
    }

    fn observe(
        &mut self,
        elapsed: Duration,
        now_ms: i64,
        run: &CoordinatorRun,
        tick: &tick_progress::TickProgress,
        ids: Option<&[String]>,
    ) -> bool {
        if !tick.matches_run(run)
            || !self.matches(run)
            || !matches!(run.status.as_str(), "running" | "draining")
        {
            return false;
        }
        let Some(identity) = tick.process_identity.as_ref() else {
            return false;
        };
        if let Some((_, _, _, pinned)) = &self.owner {
            if pinned != identity {
                return false;
            }
        } else {
            self.owner = Some((run.run_id.clone(), run.epoch, run.pid, identity.clone()));
        }
        for (id, m) in tick.milestones(now_ms) {
            if ids.is_some_and(|targets| !targets.iter().any(|target| target == id))
                || self.seen.get(id).is_some_and(|seen| *seen >= m.step)
            {
                continue;
            }
            self.seen.insert(id.into(), m.step);
            // Credit the time of publication, never the time of discovery.
            let age = Duration::from_millis(now_ms.saturating_sub(m.at_ms) as u64);
            if age >= self.window || elapsed.saturating_sub(age) > self.deadline {
                continue;
            }
            let extended = elapsed.saturating_add(self.window - age);
            self.deadline = self.deadline.max(extended.min(self.cap));
        }
        true
    }
}

#[cfg(test)]
#[path = "budget_tests.rs"]
mod tests;
