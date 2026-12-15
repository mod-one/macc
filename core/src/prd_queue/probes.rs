//! Parked registries are snapshots, never a second active coordinator.
//! Observe under queue ownership, then publish only to the same PRD revision.
use super::*;
use crate::{
    config::CoordinatorConfig,
    coordinator::{
        model::{Task, TaskRegistry},
        resume_check::{self, Category, Status},
    },
};

fn current(progress: &Progress, cfg: &CoordinatorConfig) -> bool {
    !progress.continuity.is_switching()
        && progress.next < progress.entries.len()
        && progress.entries.iter().map(|e| &e.path).eq(&cfg.prd_files)
}

pub fn has_parked_checks(root: &Path, config: Option<&CoordinatorConfig>) -> Result<bool> {
    let Some(cfg) = config.filter(|cfg| !cfg.prd_files.is_empty()) else {
        return Ok(false);
    };
    let progress = load(root)?;
    Ok(current(&progress, cfg)
        && progress.continuity.parked.iter().any(|(&index, reg)| {
            index != progress.next
                && reg.tasks.iter().any(|t| {
                    t.state == "blocked"
                        && t.task_runtime
                            .resume_checks
                            .iter()
                            .any(|r| r.category == Category::TechnicalCondition)
                })
        }))
}

pub(super) fn observed_external(root: &Path, entry: &Entry, task: &Task) -> bool {
    task.task_runtime.last_error_code.as_deref() == Some("E904")
        && resume_check::waiting_checks(root, &root.join(&entry.path), task).is_some_and(|checks| {
            checks
                .iter()
                .all(|r| r.last.as_ref().is_some_and(|v| v.status == Status::Ready))
        })
}

pub(crate) fn replay_parked(
    root: &Path,
    active: &Path,
    cfg: &CoordinatorConfig,
    mut observe: impl FnMut(&Path, &mut TaskRegistry) -> Result<bool>,
) -> Result<()> {
    let progress = load(root)?;
    if !current(&progress, cfg)
        || progress.continuity.parked.is_empty()
        || root
            .join(&progress.entries[progress.next].path)
            .canonicalize()
            .ok()
            != Some(active.canonicalize().map_err(|e| invalid(e.to_string()))?)
    {
        return Ok(());
    }
    for (&index, saved) in &progress.continuity.parked {
        let Some(entry) = progress.entries.get(index) else {
            continue;
        };
        if index == progress.next || progress.delivered_at(index) {
            continue;
        }
        let path = root.join(&entry.path);
        if !inspect(&path).is_ok_and(|(new, _)| new.fingerprint == entry.fingerprint)
            || saved
                .tasks
                .iter()
                .any(|t| t.is_active() || !entry.task_ids.contains(&t.id))
        {
            tracing::warn!(prd=%entry.path, "Skipping inconsistent retained PRD during resume checks");
            continue;
        }
        let mut snapshot = saved.clone();
        match observe(&path, &mut snapshot) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                tracing::warn!(prd=%entry.path, %error, "Deferred retained PRD observations");
                continue;
            }
        }
        // Never hold the progress fence across probes or decision-store locks.
        let guard = progress_store::lock(root)?;
        let mut latest = load(root)?;
        if !current(&latest, cfg)
            || latest.next != progress.next
            || latest.entries.get(index) != Some(entry)
            || latest.continuity.parked.get(&index) != Some(saved)
        {
            tracing::warn!(prd=%entry.path, "Discarding observations for a changed parked registry");
            continue;
        }
        latest.continuity.parked.insert(index, snapshot);
        progress_store::save_locked(root, &latest, &guard)?;
    }
    Ok(())
}
