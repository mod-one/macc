//! Only the synchronous engine reconciliation may extend its own stage.
//! No timer, preview, or separate command can publish liveness on its behalf.
use super::{lock, read, write, TickProgress};
use crate::{coordinator_storage::CoordinatorRun, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
};

pub const STARTUP: &str = "startup recovery";
pub const SYNC: &str = "synchronize PRD";
/// One initial stall window plus at most three additional windows.
pub const MAX_WINDOWS: u32 = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    RetainedSnapshot,
    ContractPublished,
    SnapshotPinned,
    MergeValidated,
    CheckoutAuthorized,
    CheckoutWritten,
    CheckoutPublished,
    IntegratedSnapshot,
    CheckpointPublished,
    Finalized,
    RegistryPublished,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Milestone {
    pub step: Step,
    pub at_ms: i64,
}

impl TickProgress {
    pub fn matches_run(&self, run: &CoordinatorRun) -> bool {
        self.run_id == run.run_id && self.epoch == run.epoch && i64::from(self.pid) == run.pid
    }

    pub fn milestones(&self, now_ms: i64) -> impl Iterator<Item = (&str, Milestone)> {
        self.recovery.iter().filter_map(move |(id, m)| {
            (matches!(self.stage.as_str(), STARTUP | SYNC)
                && !id.is_empty()
                && (self.since_ms..=now_ms).contains(&m.at_ms))
            .then_some((id.as_str(), *m))
        })
    }
}

struct Owner {
    root: PathBuf,
    run: String,
    epoch: i64,
}
thread_local! {
    static OWNER: RefCell<Option<Owner>> = const { RefCell::new(None) };
}

pub(crate) fn scoped<T>(root: &Path, run: &str, epoch: i64, sync: impl FnOnce() -> T) -> T {
    struct Restore(Option<Owner>);
    impl Drop for Restore {
        fn drop(&mut self) {
            OWNER.set(self.0.take());
        }
    }
    let _restore = Restore(OWNER.replace(Some(Owner {
        root: root.into(),
        run: run.into(),
        epoch,
    })));
    sync()
}

fn publish(root: &Path, advance: impl FnOnce(&mut TickProgress, i64) -> bool) {
    // Diagnostic publication must never turn a committed handoff into a failure.
    let result = OWNER.with_borrow(|owner| -> Result<()> {
        let Some(owner) = owner.as_ref().filter(|o| o.root == root) else {
            return Ok(());
        };
        let _lock = lock(root)?;
        let Some(mut tick) = read(root)? else {
            return Ok(());
        };
        if tick.run_id == owner.run
            && tick.epoch == owner.epoch
            && tick.pid == std::process::id()
            && matches!(tick.stage.as_str(), STARTUP | SYNC)
            && advance(&mut tick, Utc::now().timestamp_millis())
        {
            write(root, &tick)?;
        }
        Ok(())
    });
    if let Err(error) = result {
        tracing::warn!(%error, "Cannot report coordinator recovery milestone");
    }
}

pub(crate) fn report(root: &Path, task: &str, step: Step) {
    publish(root, |tick, now| {
        if task.is_empty() || tick.recovery.get(task).is_some_and(|m| m.step >= step) {
            return false;
        }
        let at_ms = now.max(tick.recovery.get(task).map_or(tick.since_ms, |m| m.at_ms));
        tick.recovery.insert(task.into(), Milestone { step, at_ms });
        true
    });
}

pub(crate) fn registry_published(root: &Path) {
    publish(root, |tick, now| {
        let mut changed = false;
        for m in tick
            .recovery
            .values_mut()
            .filter(|m| m.step == Step::Finalized)
        {
            m.step = Step::RegistryPublished;
            m.at_ms = now.max(m.at_ms);
            changed = true;
        }
        changed
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::tick_progress::enter;

    #[test]
    fn only_forward_progress_in_the_owning_sync_updates_the_record() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let tick = || read(root).unwrap().unwrap();
        for stage in [STARTUP, SYNC] {
            enter(root, "run", 2, stage, None).unwrap();
            let original = tick();
            assert!(original.recovery.is_empty());
            report(root, "A", Step::Finalized);
            scoped(root, "run", 1, || report(root, "A", Step::Finalized));
            assert_eq!(tick(), original);
            scoped(root, "run", 2, || {
                report(root, "A", Step::CheckoutPublished);
                let before = tick();
                report(root, "A", Step::CheckoutPublished);
                report(root, "A", Step::ContractPublished);
                assert_eq!(tick(), before);
                report(root, "B", Step::RetainedSnapshot);
                report(root, "A", Step::Finalized);
                registry_published(root);
            });
            report(root, "B", Step::Finalized);
            let latest = tick();
            assert_eq!(latest.since_ms, original.since_ms);
            assert_eq!(latest.recovery["A"].step, Step::RegistryPublished);
            assert_eq!(latest.recovery["B"].step, Step::RetainedSnapshot);
            assert!(latest.activity.is_none());
        }
    }
}
