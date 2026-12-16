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
            let mut registry = registry;
            let task = registry.find_task_mut(id).unwrap();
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
            macc_core::coordinator::state::coordinator_state_registry_save(
                &paths.root,
                &args,
                &registry.to_value()?,
            )?;
        } else {
            // Crash recovery runs only with the coordinator stopped; preserve committed work for reconciliation.
            let mut registry = registry;
            let task = registry.find_task_mut(id).unwrap();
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
            macc_core::coordinator::state::coordinator_state_registry_save(
                &paths.root,
                &args,
                &registry.to_value()?,
            )?;
        }
    }
    Ok(())
}

/// Reconcile the original worker even when an operator already moved the task
/// to todo. Replays after a partial handoff keep the original assignment.
pub(super) fn resume_published(
    paths: &ProjectPaths,
    canonical: &CanonicalConfig,
    candidate: &super::candidate::Candidate,
) -> Result<()> {
    use macc_core::coordinator::{model::TaskRegistry, repair_handoff, state};
    use serde_json::json;
    use std::path::Path;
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
        let revision = if task.has_worktree_attached() {
            let revision = repair_handoff::reconcile_task(&paths.root, task, &reference)?;
            let worker = Path::new(task.worktree_path().unwrap());
            candidate.verify_files(worker, &revision)?;
            candidate.verify_files(worker, &macc_core::git::worktree_content_tree(worker)?)?;
            task.ensure_runtime().extra.insert(
                repair_handoff::RESUME_KEY.into(),
                json!({"base":revision,"evidence":candidate.proof}),
            );
            revision
        } else {
            super::workspace::target(&paths.root, config)?.base
        };
        task.ensure_runtime().extra.insert(
            repair_handoff::CANDIDATE_KEY.into(),
            json!({"incident":candidate.incident,"candidate":candidate.commit,"revision":revision,"paths":candidate.paths}),
        );
        state::coordinator_state_registry_save(&paths.root, &args, &registry.to_value()?)?;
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
