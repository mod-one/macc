//! Shared pre-spawn checks for initial dispatch and retry of retained Apply failures.
use super::launch::decision_environment;
use super::*;
use crate::coordinator::EventKind;
pub(crate) struct Prepared {
    pub(crate) current_exe: PathBuf,
    pub(crate) epoch: i64,
    pub(crate) timeout: usize,
    pub(crate) routing_env: Vec<(&'static str, String)>,
}

pub(super) async fn prepare(
    repo_root: &Path,
    prd_file: &Path,
    canonical: &crate::config::CanonicalConfig,
    coordinator: Option<&crate::config::CoordinatorConfig>,
    env_cfg: &CoordinatorEnvConfig,
    claim: &DispatchClaim,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<Prepared> {
    let expected_prd = crate::coordinator::helpers::scoped_prd_for_task(prd_file, &claim.task_id)?;
    ensure_tool_json_for_tool(repo_root, &claim.worktree_path, &claim.tool)?;
    let worktree_paths = crate::ProjectPaths::from_root(&claim.worktree_path);
    crate::init(&worktree_paths, false)?;
    let canonical_yaml = canonical.to_yaml().map_err(|e| {
        MaccError::Validation(format!(
            "Failed to serialize canonical config for worktree dispatch apply: {}",
            e
        ))
    })?;
    crate::atomic_write(
        &worktree_paths,
        &worktree_paths.config_path,
        canonical_yaml.as_bytes(),
    )?;
    let mut apply_cmd = tokio::process::Command::new(std::env::current_exe().map_err(|e| {
        MaccError::Validation(format!("Failed to resolve current executable path: {}", e))
    })?);
    apply_cmd
        .current_dir(repo_root)
        .env("MACC_INTERNAL_INVOCATION", "1")
        .arg("--cwd")
        .arg(repo_root)
        .arg("worktree")
        .arg("apply")
        .arg(claim.worktree_path.to_string_lossy().to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let apply_output = apply_cmd.output().await.map_err(|e| MaccError::Io {
        path: claim.worktree_path.to_string_lossy().into(),
        action: "run worktree apply for coordinator dispatch".into(),
        source: e,
    })?;
    if !apply_output.status.success() {
        let error = worktree_apply_error(repo_root, claim, &apply_output);
        let _ = append_coordinator_event_with_severity(
            repo_root,
            EventKind::WorktreeApplyFailed,
            &claim.task_id,
            "dispatch",
            "failed",
            &error.to_string(),
            "blocking",
        );
        if let Some(log) = logger {
            let _ = log.note(format!("- {}", error));
        }
        return Err(error);
    }
    // Use stale_in_progress_seconds as the per-phase hard kill timeout, matching
    // the FSM path (fsm.rs). Default is 0 (disabled) — consistent with
    // CoordinatorConfigResolved::resolve returning 0 when not configured.
    let phase_timeout_seconds = env_cfg.stale_in_progress_seconds.unwrap_or_else(|| {
        let cfg = CoordinatorConfigResolved::resolve(coordinator);
        cfg.stale_in_progress_seconds
    });
    if !ensure_expected_worktree_branch(&claim.worktree_path, &claim.branch)? {
        return Err(MaccError::Coordinator {
            code: "worktree_head_mismatch",
            message: claim.branch.clone(),
        });
    }
    let current_exe = std::env::current_exe().map_err(|e| {
        MaccError::Validation(format!("Failed to resolve current executable path: {}", e))
    })?;
    let epoch = std::env::var("COORDINATOR_EPOCH")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    // Compute model routing decision for this task (spec §8–§11).
    // Reads routing_hints from the task's extra fields; defaults to Standard if absent.
    let mut routing_env = compute_routing_env(repo_root, &claim.task_id, canonical);
    routing_env.push(("MACC_BASE_REF", claim.base_branch.clone()));
    if claim.resume_attempt > 0 {
        routing_env.push(("MACC_RESUME_ATTEMPT", claim.resume_attempt.to_string()));
    }
    routing_env.extend(decision_environment(repo_root, claim, &current_exe)?);

    // Apply and context preparation can take time. Check the actual worker
    // file after those operations, immediately before the performer starts.
    crate::coordinator::scoped_prd::verify_dispatch(
        &expected_prd,
        &claim.task_id,
        &claim.worktree_path,
    )?;
    crate::session_store::checkpoints::verify_launch(
        repo_root,
        &claim.task_id,
        "dev",
        &claim.worktree_path,
    )?;
    Ok(Prepared {
        current_exe,
        epoch,
        timeout: phase_timeout_seconds,
        routing_env,
    })
}

pub(crate) async fn retry_apply(
    root: &Path,
    canonical: &crate::config::CanonicalConfig,
    cfg: Option<&crate::config::CoordinatorConfig>,
    env: &CoordinatorEnvConfig,
    task: &crate::coordinator::model::Task,
    worktree: &Path,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<Prepared> {
    let claim = DispatchClaim {
        task_id: task.id.clone(),
        worktree_path: worktree.to_owned(),
        branch: task
            .branch()
            .ok_or_else(|| MaccError::Validation("Missing retained worker branch".into()))?
            .into(),
        tool: task
            .task_tool()
            .ok_or_else(|| MaccError::Validation("Missing retained tool".into()))?
            .into(),
        claim_id: task
            .task_runtime
            .claim_id
            .clone()
            .ok_or_else(|| MaccError::Validation("Missing retained claim".into()))?,
        base_branch: task.base_branch(&CoordinatorConfigResolved::resolve(cfg).reference_branch),
        resume_attempt: 0,
        active_session_id: None,
    };
    let prd = crate::prd_queue::active_path(root, cfg, env.prd.as_deref())?;
    prepare(root, &prd, canonical, cfg, env, &claim, logger).await
}
