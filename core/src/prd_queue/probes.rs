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
                        && (crate::coordinator::phase_diagnostics::blocked_decision_id(t).is_some()
                            || t.task_runtime
                                .resume_checks
                                .iter()
                                .any(|r| r.category == Category::TechnicalCondition))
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
        let observed = match observe(&path, &mut snapshot) {
            Ok(changed) => changed,
            Err(error) => {
                tracing::warn!(prd=%entry.path, %error, "Deferred retained PRD observations");
                continue;
            }
        };
        // Include decisions answered between sweeps, even without a new observation.
        let reconciled = match reconcile_answers(root, cfg, entry, &mut snapshot) {
            Ok(changed) => changed,
            Err(error) => {
                tracing::warn!(prd=%entry.path, %error, "Deferred decision reconciliation for retained PRD");
                false
            }
        };
        if !observed && !reconciled {
            continue;
        }
        crate::coordinator::task_selector::reconcile_task_blocks(
            &mut snapshot,
            &crate::coordinator::helpers::now_iso_coordinator(),
        );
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

/// Project only the exact, published answers of this inactive plan. Keep the
/// decision link so activation performs native checkpoint and Git reconciliation.
fn reconcile_answers(
    root: &Path,
    cfg: &CoordinatorConfig,
    entry: &Entry,
    saved: &mut TaskRegistry,
) -> Result<bool> {
    use crate::coordinator::{
        decisions, phase_diagnostics::blocked_decision_id, RuntimeStatus, WorkflowState,
    };
    use continuity::evidence::{registered_wait, DecisionWait};
    if !saved.tasks.iter().any(|t| blocked_decision_id(t).is_some()) {
        return Ok(false);
    }
    let Some(store) = decisions::Store::inspect_registered(root)? else {
        return Ok(false);
    };
    let reference = continuity::reference(cfg);
    let mut resolved = Vec::new();
    for (index, task) in saved.tasks.iter().enumerate() {
        let Some(id) = blocked_decision_id(task) else {
            continue;
        };
        if task.is_human_approval_gate()
            || !task.external_block_is_cleared()
            || task.task_runtime.pid.is_some()
            || registered_wait(root, entry, saved, task, Some((&store, &reference)))?
                != Some(DecisionWait::Answered { projected: true })
        {
            continue;
        }
        let decision = store.decision(id)?;
        if decision.status != "resolved" {
            continue;
        }
        let plan = store.plan(&decision.plan_id)?;
        if saved.extra.get("decision_plan_id").and_then(Value::as_str) != Some(plan.id.as_str()) {
            continue;
        }
        let mut other_wait = false;
        for other in store.applicable_decisions(&plan)? {
            if decisions::blocks_task(&other.status)
                && store.decision_applies(&plan, &other, &task.id)?
                && !store.project_instruction_reconciled_for_plan(&other, &plan)?
            {
                other_wait = true;
                break;
            }
        }
        if !other_wait {
            resolved.push(index);
        }
    }
    for &index in &resolved {
        let task = &mut saved.tasks[index];
        task.set_workflow_state(WorkflowState::Todo);
        let rt = &mut task.task_runtime;
        rt.set_status(RuntimeStatus::Idle);
        rt.clear_last_error_details();
        rt.last_error = None;
        rt.completion_kind = None;
        rt.extra.remove("decision_wait_action");
        rt.extra.remove("decision_wait_reason");
        rt.extra
            .insert("decision_wait_status".into(), "resolved".into());
    }
    Ok(!resolved.is_empty())
}
