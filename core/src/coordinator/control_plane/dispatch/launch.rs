//! Prepare and launch a performer; pre-spawn failures retain task ownership evidence.
use super::*;

pub(super) async fn launch_performer(
    ctx: LaunchPerformerContext<'_>,
    claim: &DispatchClaim,
) -> Result<Option<coordinator_runtime::LaunchedGroup>> {
    let LaunchPerformerContext {
        repo_root,
        prd_file,
        canonical,
        coordinator,
        env_cfg,
        state,
        logger,
    } = ctx;
    let prepared = super::prepare::prepare(
        repo_root,
        prd_file,
        canonical,
        coordinator,
        env_cfg,
        claim,
        logger,
    )
    .await;
    let super::prepare::Prepared {
        current_exe,
        epoch,
        timeout: phase_timeout_seconds,
        routing_env,
    } = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            if let Some(wait) =
                crate::coordinator::decisions::pending_for_task(repo_root, &claim.task_id)?
                    .filter(|_| error.to_string().contains("DM_PENDING:"))
            {
                let value = crate::coordinator::state::coordinator_state_registry_load(
                    repo_root,
                    &BTreeMap::new(),
                )?;
                let mut registry = crate::coordinator::model::TaskRegistry::from_value(&value)?;
                if let Some(task) = registry.find_task_mut(&claim.task_id) {
                    if task.task_runtime.claim_id.as_deref() != Some(&claim.claim_id)
                        || task.workflow_state() != Some(crate::coordinator::WorkflowState::Claimed)
                        || task.task_runtime.pid.is_some()
                    {
                        return Err(error);
                    }
                    task.set_workflow_state(crate::coordinator::WorkflowState::Blocked);
                    task.task_runtime.pid = None;
                    wait.apply(&mut task.task_runtime);
                }
                let mut value = registry.to_value()?;
                crate::coordinator::helpers::recompute_resource_locks_from_tasks(&mut value);
                crate::coordinator::state::coordinator_state_registry_save(
                    repo_root,
                    &BTreeMap::new(),
                    &value,
                )?;
                return Ok(None);
            }
            let scoped_conflict = matches!(error, MaccError::ScopedPrd(_));
            let recorded = super::failure::record(repo_root, claim, error, logger)?;
            if scoped_conflict {
                return Ok(None);
            }
            return Err(recorded);
        }
    };

    let group = coordinator_runtime::spawn_performer_job(
        &current_exe,
        repo_root,
        &claim.task_id,
        &claim.base_branch,
        &claim.worktree_path,
        &state.event_tx,
        &mut state.join_set,
        phase_timeout_seconds,
        state.performer_ipc_addr.as_deref(),
        &claim.claim_id,
        epoch,
        &routing_env,
        state.activity_wake.clone(),
    )
    .map_err(|error| {
        super::failure::record(repo_root, claim, error, logger).unwrap_or_else(|error| error)
    })?;
    let mut registry =
        crate::coordinator::state::coordinator_state_registry_load(repo_root, &BTreeMap::new())?;
    coordinator_engine::apply_dispatch_group_in_registry(
        &mut registry,
        &claim.task_id,
        group.as_ref(),
    )?;
    let keys = crate::coordinator::quota_scope::keys(
        repo_root,
        &registry,
        canonical,
        &state.normalizer_registry,
    );
    if let Some(key) = keys
        .get(&claim.task_id)
        .and_then(|keys| keys.get(&claim.tool))
    {
        let mut typed = crate::coordinator::model::TaskRegistry::from_value(&registry)?;
        if let Some(task) = typed.find_task_mut(&claim.task_id) {
            task.task_runtime
                .extra
                .insert("quota_scope_key".into(), key.clone().into());
        }
        registry = typed.to_value()?;
    }

    set_registry_updated_at(&mut registry);
    crate::coordinator::state::coordinator_state_registry_save(
        repo_root,
        &BTreeMap::new(),
        &registry,
    )?;
    if let Some(log) = logger {
        let _ = log.note(format!("- Lifecycle task={} stage=run", claim.task_id));
    }
    Ok(group)
}

/// The same immutable attempt is used by the context, receipt and performer.
pub(super) fn decision_environment(
    repo_root: &Path,
    claim: &DispatchClaim,
    current_exe: &Path,
) -> Result<Vec<(&'static str, String)>> {
    let mut env = Vec::new();
    if let Some((context, file)) = crate::coordinator::decisions::prepare_context(
        repo_root,
        &claim.task_id,
        "dev",
        &claim.worktree_path,
        &claim.claim_id,
    )? {
        env.extend([
            ("MACC_DECISION_ROOT", repo_root.display().to_string()),
            ("MACC_DECISION_PLAN", context.plan_id),
            ("MACC_DECISION_ATTEMPT", claim.claim_id.clone()),
            ("MACC_DECISION_PHASE", "dev".into()),
            ("MACC_DECISION_CONTEXT_FILE", file.display().to_string()),
            ("MACC_DECISION_CLI", current_exe.display().to_string()),
        ]);
    }
    Ok(env)
}
