//! Resume repaired roots through the existing coordinator state contract.
use macc_core::config::CanonicalConfig;
use macc_core::coordinator::types::CoordinatorEnvConfig;
use macc_core::supervisor::incident;
use macc_core::{MaccError, ProjectPaths, Result};
pub(super) fn requeue(
    paths: &ProjectPaths,
    canonical: &CanonicalConfig,
    ids: &[String],
    proof: &str,
    restart_only: bool,
) -> Result<()> {
    // Existing unblock API reconciles dependency descendants and records operator evidence.
    let config = canonical.automation.coordinator.as_ref();
    let env = CoordinatorEnvConfig::default();
    let mut args = std::collections::BTreeMap::new();
    if let Some(mode) = config.and_then(|c| c.storage_mode.as_ref()) {
        args.insert("storage-mode".into(), mode.clone());
    }
    for id in ids {
        let value =
            macc_core::coordinator::state::coordinator_state_registry_load(&paths.root, &args)?;
        let registry = macc_core::coordinator::model::TaskRegistry::from_value(&value)?;
        let task = registry
            .find_task(id)
            .ok_or_else(|| MaccError::Validation(format!("Unknown repaired task {id}")))?;
        if task.state == "todo"
            && (task.task_runtime.last_error_code.as_deref() == Some("E903")
                || macc_core::session_store::checkpoints::recovery::queued_prelaunch(task))
        {
            // Already queued: never reset its assignment. Check current authority
            // again before allowing the coordinator to resume this task.
            if let Some(wait) =
                macc_core::coordinator::decisions::pending_for_task(&paths.root, id)?
            {
                return Err(MaccError::Validation(wait.reason()));
            }
            continue;
        }
        if !incident::repair_candidate(task) {
            return Err(MaccError::Validation(format!(
                "Task {id} is not an eligible repair root"
            )));
        }
        if task.state == "blocked" {
            let mut request = macc_core::coordinator::control::Request::new(task, proof)?;
            request.restart_only = restart_only;
            macc_core::service::coordinator_workflow::submit_unblock_request(
                paths, config, &env, &request,
            )?;
        } else if incident::in_flight_phase(task) {
            // Between phases: the restarted run resumes the pending phase from
            // this state. Resetting it to todo would discard the delivered
            // work's progress (tests passed, review recorded). Only drop the
            // dead process reference.
            let expected = task;
            let mut updated = expected.clone();
            let task = &mut updated;
            if task.has_worktree_attached() {
                let reference =
                    macc_core::config::CoordinatorConfigResolved::resolve(config).reference_branch;
                macc_core::coordinator::repair_handoff::reconcile_task(
                    &paths.root,
                    task,
                    &reference,
                )?;
            }
            task.ensure_runtime().pid = None;
            macc_core::coordinator::state::replace_phase_task(paths, &args, expected, task)?;
        } else {
            // Crash recovery runs only with the coordinator stopped; preserve committed work for reconciliation.
            let expected = task;
            let mut updated = expected.clone();
            let task = &mut updated;
            let reference =
                macc_core::config::CoordinatorConfigResolved::resolve(config).reference_branch;
            let base = if task.has_worktree_attached() {
                Some(macc_core::coordinator::repair_handoff::reconcile_task(
                    &paths.root,
                    task,
                    &reference,
                )?)
            } else {
                None
            };
            task.set_workflow_state(macc_core::coordinator::WorkflowState::Todo);
            if let Some(base) = base {
                task.ensure_runtime().extra.insert(
                    macc_core::coordinator::repair_handoff::RESUME_KEY.into(),
                    serde_json::json!({"base":base,"evidence":proof}),
                );
            }
            task.ensure_runtime().pid = None;
            task.ensure_runtime()
                .set_status(macc_core::coordinator::RuntimeStatus::Idle);
            macc_core::coordinator::state::replace_phase_task(paths, &args, expected, task)?;
        }
    }
    Ok(())
}

/// Reconcile the original worker even when an operator already moved the task
/// to todo. Replays after a partial handoff keep the original assignment.
pub(super) async fn resume_published(
    paths: &ProjectPaths,
    canonical: &CanonicalConfig,
    candidate: &super::candidate::Candidate,
    progress: &super::report::Progress<'_>,
    report: &mut super::report::Intervention,
) -> Result<()> {
    use macc_core::coordinator::decisions as dm;
    use macc_core::coordinator::{model::TaskRegistry, repair_handoff, state};
    use serde_json::json;
    let config = canonical.automation.coordinator.as_ref();
    let mut args = std::collections::BTreeMap::new();
    if let Some(mode) = config.and_then(|c| c.storage_mode.as_ref()) {
        args.insert("storage-mode".into(), mode.clone());
    }
    let reference = macc_core::config::CoordinatorConfigResolved::resolve(config).reference_branch;
    let load =
        || TaskRegistry::from_value(&state::coordinator_state_registry_load(&paths.root, &args)?);
    for id in &candidate.diagnosis.task_ids {
        let mut registry = load()?;
        let task = registry
            .find_task_mut(id)
            .ok_or_else(|| MaccError::Validation(format!("Unknown repaired task {id}")))?;
        if let Some(wait) = macc_core::coordinator::decisions::pending_for_task(&paths.root, id)? {
            return Err(MaccError::Validation(wait.reason()));
        }
        let needs_requeue = task.state != "todo";
        if task.is_merged() {
            continue;
        }
        if task.is_human_approval_gate()
            || task.blocked_on_external.is_some()
            || (needs_requeue && !incident::repair_candidate(task))
        {
            return Err(MaccError::Validation(format!(
                "Repaired root {id} is no longer eligible for worker handoff"
            )));
        }
        let expected = task.clone();
        let plan = if task.has_worktree_attached() {
            Some(
                super::repair::published::preview(
                    canonical, progress, report, candidate, task, &reference,
                )
                .await?,
            )
        } else {
            None
        };
        progress.policy.ensure_not_stopped(paths)?;
        let current_config = macc_core::load_canonical_config(&paths.config_path)?;
        if current_config.automation.supervisor != canonical.automation.supervisor
            || current_config.automation.coordinator != canonical.automation.coordinator
        {
            return Err(MaccError::Validation(
                "Recovery configuration changed during handoff. Retry with the updated policy."
                    .into(),
            ));
        }
        candidate.check(&paths.root, progress.config)?;
        if let Some(wait) = dm::pending_for_task(&paths.root, id)? {
            return Err(MaccError::Validation(wait.reason()));
        }
        // Never save the pre-validation registry over changes to another task.
        let current = load()?;
        let fresh = current
            .find_task(id)
            .ok_or_else(|| MaccError::Validation(format!("Repaired task {id} disappeared")))?;
        if fresh != &expected {
            return Err(MaccError::Validation(format!(
                "Repaired task {id} changed during handoff"
            )));
        }
        let binding = if let Some(plan) = plan {
            let binding = plan.install(&paths.root, task, &reference)?;
            task.ensure_runtime().extra.insert(
                repair_handoff::RESUME_KEY.into(),
                json!({"base":binding.revision,"evidence":candidate.proof}),
            );
            binding
        } else {
            dm::RepairBinding {
                candidate: candidate.commit.clone(),
                revision: super::workspace::target(&paths.root, config)?.base,
                paths: candidate.paths.clone(),
                integrated: None,
            }
        };
        let mut record = json!(binding);
        record["incident"] = json!(candidate.incident);
        task.ensure_runtime()
            .extra
            .insert(repair_handoff::CANDIDATE_KEY.into(), record);
        state::replace_phase_task(paths, &args, &expected, task)?;
        // Checkpoint recovery during unblock now observes the published files
        // and their bound context, even when it rejects the first preflight.
        if needs_requeue {
            requeue(
                paths,
                canonical,
                std::slice::from_ref(id),
                &candidate.proof,
                false,
            )?;
        }
    }
    Ok(())
}
