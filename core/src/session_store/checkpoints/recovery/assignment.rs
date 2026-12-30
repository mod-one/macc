//! Recover a development attempt's checkout before reserving another worker.
use super::*;
use crate::coordinator::{
    model::{Task, TaskRegistry},
    task_selector::ResumeWorktree,
    worktree_roles,
};

pub fn prelaunch_block(task: &Task) -> bool {
    !task.manual_review_held()
        && task.state == "blocked"
        && !task.is_human_approval_gate()
        && task.blocked_on_external.is_none()
        && task.task_runtime.current_phase.as_deref() == Some("dev")
        && task.task_runtime.last_error_origin.as_deref() == Some("checkpoint_preflight")
        && task.task_runtime.last_error_code.as_deref() == Some("E903")
}

pub fn queued_prelaunch(task: &Task) -> bool {
    task.is_awaiting_same_worktree_retry()
        && task
            .task_runtime
            .extra
            .get("retained_dispatch_recovery")
            .is_some_and(|receipt| {
                receipt["claim_id"].as_str() == task.task_runtime.claim_id.as_deref()
                    && receipt["receipt"]["task_id"].as_str() == Some(task.id.as_str())
            })
}

/// Generic requeue clears the assignment. A retained incident must instead use
/// the coordinator path that verifies the checkout and preserves its budget.
pub fn guard_fresh_retry(task: &Task) -> Result<()> {
    if prelaunch_block(task) {
        return Err(error(format!(
            "{} retains a worker checkpoint. Run `macc coordinator resume`.",
            task.id
        )));
    }
    if task.task_runtime.last_error_code.as_deref() == Some("E902")
        && task.task_runtime.completion_kind.as_deref() == Some("error_with_changes")
    {
        return Err(error(format!("E902: retry budget spent for {}. Review the retained work and increase phase_runner_max_attempts before unblocking the task.", task.id)));
    }
    Ok(())
}

pub(crate) fn check_worker(
    root: &Path,
    registry: &TaskRegistry,
    task: &str,
    path: &Path,
    branch: &str,
) -> Result<()> {
    if let Some(owner) = registry.tasks.iter().find(|other| {
        other.id != task
            && !other.satisfies_dependants()
            && other
                .worktree_path()
                .is_some_and(|p| worktree_roles::same_path(Path::new(p), path))
    }) {
        return Err(error(format!(
            "{CODE}: worker {} belongs to task {}; cannot resume {task} there",
            path.display(),
            owner.id
        )));
    }
    let obstacle = if worktree_roles::reserved(path) {
        Some("reserved for another role")
    } else if !super::super::slot_reassignment::slot(root, path, task) {
        Some("managed slot or scoped task identity differs")
    } else if !crate::git::worktrees_for_branch(root, branch)?
        .iter()
        .any(|registered| worktree_roles::same_path(registered, path))
        || crate::git::current_branch_name(path)? != branch
    {
        Some("Git branch or registered checkout differs")
    } else if !crate::coordinator::engine::is_worktree_healthy(path) {
        Some("Git has a lock or unfinished operation")
    } else if crate::coordinator::scoped_prd::worker_busy(registry, path) {
        return Err(error(format!(
            "{} task {task} awaits worker {} ({branch}): worker process still active",
            crate::prd_queue::reporting::RESOURCE_WAIT,
            path.display()
        )));
    } else {
        None
    };
    if let Some(obstacle) = obstacle {
        return Err(error(format!(
            "{CODE}: {} ({branch}), task {task}: {obstacle}; work preserved",
            path.display()
        )));
    }
    Ok(())
}

enum Assignment {
    Available,
    Retained(ResumeWorktree),
    TransferRequired,
}

/// Called before claiming a dispatch. Old registries can have released a worker
/// even though its checkout still contains the previous attempt's changes.
pub(crate) fn retry_worker(
    root: &Path,
    registry: &TaskRegistry,
    task: &Task,
    base: &str,
) -> Result<Option<ResumeWorktree>> {
    let rt = &task.task_runtime;
    let reported = rt.completion_kind.as_deref() == Some("error_with_changes");
    if !reported
        && rt.retries_count() == 0
        && (rt.last_worktree_path.is_none()
            || rt.last_worktree_path.as_deref() == task.worktree_path())
    {
        return Ok(None);
    }
    let _roles = worktree_roles::lock(root)?;
    match retry_worker_locked(root, registry, task, (!reported).then_some(base))? {
        Assignment::Retained(binding) => Ok(Some(binding)),
        Assignment::Available => Ok(None),
        Assignment::TransferRequired => Err(error(format!(
            "{CODE}: both retained workers hold work; reconcile the assignment before resuming"
        ))),
    }
}

fn retry_worker_locked(
    root: &Path,
    registry: &TaskRegistry,
    task: &Task,
    inspect_against_base: Option<&str>,
) -> Result<Assignment> {
    let sqlite = root.join(".macc/memory.db").exists()
        && authority(root)?.is_some_and(|a| a.mode == "sqlite");
    let _guard = sqlite.then(|| lock(root)).transpose()?;
    let store = sqlite.then(|| db::active(root)).transpose()?;
    let checkpoint = match &store {
        Some((db, auth)) if ready(db)? => latest(db, &auth.project_id, &task.id, "performer")?,
        _ => None,
    };
    if let (Some((db, _)), Some(c)) = (&store, &checkpoint) {
        let retired: bool = sql(db.query_row(
            "SELECT validation_state='retired' FROM task_checkpoints WHERE id=?1",
            [&c.id],
            |r| r.get(0),
        ))?;
        if retired {
            return if inspect_against_base.is_some() {
                Ok(Assignment::Available)
            } else {
                Err(error(format!(
                    "{CODE}: checkpoint {} is retired; inspect the retained attempt",
                    c.id
                )))
            };
        }
    }
    let last = task
        .task_runtime
        .last_worktree_path
        .as_deref()
        .zip(task.task_runtime.last_branch.as_deref());
    let bound = task.worktree_path().zip(task.branch());
    let binding = checkpoint
        .as_ref()
        .map(|c| (c.worktree.as_str(), c.branch.as_str()))
        .or(last)
        .or(bound);
    let Some((path, branch)) = binding else {
        if inspect_against_base.is_some() {
            return Ok(Assignment::Available);
        }
        return Err(error(format!(
            "{CODE}: missing retained worker or branch for {}; inspect the previous attempt",
            task.id
        )));
    };
    let source = Path::new(path);
    if let Some(base) = inspect_against_base {
        // Historical slots that were legitimately released may already belong
        // to another task. Only attribute edits to a verifiable original slot.
        if checkpoint.is_none() && !super::super::slot_reassignment::slot(root, source, &task.id) {
            return Ok(Assignment::Available);
        }
        let revision = crate::git::head_commit(source)?;
        if git_state::changed_paths(source)?.is_empty()
            && crate::git::merge_base_is_ancestor(root, &revision, &format!("refs/heads/{base}"))?
        {
            return Ok(Assignment::Available);
        }
    }
    let target = task.worktree_path().map(Path::new);
    let mut workers = vec![source];
    if let Some(other) = target.filter(|p| !worktree_roles::same_path(source, p)) {
        workers.push(other);
    }
    if let Some((db, _)) = &store {
        for worker in &workers {
            reservation::check(root, &task.id, worker)?;
            super::super::lifecycle::idle(db, &worker.to_string_lossy())?;
        }
    }
    check_worker(root, registry, &task.id, source, branch)?;
    if let Some(c) = checkpoint.as_ref() {
        if c.phase != "dev"
            || !git_state::descends_from(source, &c.source_revision)
            || git_state::task_sources(source, &task.id)?.1 != c.source_hashes
        {
            return Err(error(format!("{CODE}: retained development checkpoint for {} differs from its worker contract or revision", task.id)));
        }
    }
    if let Some(other) = workers.get(1) {
        check_worker(
            root,
            registry,
            &task.id,
            other,
            task.branch().unwrap_or_default(),
        )?;
        let current = git_state::snapshot(other)?;
        // A competing edit, index entry or commit keeps the destination owned.
        if !current.changed.is_empty() || !git_state::descends_from(source, &current.revision) {
            return Ok(Assignment::TransferRequired);
        }
    }
    Ok(Assignment::Retained(ResumeWorktree {
        path: path.into(),
        branch: branch.into(),
    }))
}

/// Stopped-queue and supervisor recovery use the same guarded assignment and
/// reconciliation. Keep the task blocked until every native check succeeds.
pub fn recover_prelaunch(root: &Path, expected: &Task) -> Result<Value> {
    let paths = crate::ProjectPaths::from_root(root);
    let config = crate::load_canonical_config(&paths.config_path)?;
    let cfg = config.automation.coordinator.as_ref();
    let mut args = Default::default();
    crate::service::coordinator_workflow::apply_storage_mode_args(
        &mut args,
        &Default::default(),
        cfg,
    );
    let reader = crate::coordinator_storage::CoordinatorReader::configured(
        &paths,
        cfg,
        &Default::default(),
    )?;
    let roles = worktree_roles::lock(root)?;
    // Heartbeats overlay the read model independently of registry CAS.
    let registry = super::maintenance::registry(root)?;
    let mut observed = expected.clone();
    if let Some(raw) = registry.find_task(&expected.id) {
        observed
            .task_runtime
            .last_heartbeat
            .clone_from(&raw.task_runtime.last_heartbeat);
    }
    let expected = &observed;
    if !prelaunch_block(expected) || registry.find_task(&expected.id) != Some(expected) {
        return Err(error(
            "Retained pre-launch incident changed; refresh the task",
        ));
    }
    if crate::coordinator::decisions::pending_for_task(root, &expected.id)?.is_some() {
        return Err(error(
            "DM_PENDING: resolve the outstanding decision before recovery",
        ));
    }
    let limit = crate::config::CoordinatorConfigResolved::resolve(cfg)
        .phase_runner_max_attempts
        .max(1);
    if expected.task_runtime.retries_count() > limit {
        return Err(error(format!(
            "E902: retry budget spent for {}; work preserved",
            expected.id
        )));
    }
    let mut task = expected.clone();
    let binding = retry_worker_locked(root, &registry, &task, None)?;
    let receipt = if let Assignment::Retained(binding) = binding {
        let worker = task.ensure_worktree();
        if worker.worktree_path.as_ref() != Some(&binding.path)
            || worker.branch.as_ref() != Some(&binding.branch)
        {
            worker.worktree_path = Some(binding.path.clone());
            worker.branch = Some(binding.branch.clone());
            worker.last_commit = Some(crate::git::head_commit(Path::new(&binding.path))?);
            worker.session_id = None;
            task.task_runtime.active_session_id = None;
            crate::coordinator::state::replace_phase_task(&paths, &args, expected, &task)?;
        }
        drop(roles);
        json!({"task_id":task.id,"resumed_worktree":binding.path,"previous_assignment":expected.worktree_path(),"copied":[]})
    } else {
        drop(roles);
        preserve_task_work(root, &task.id)?
    };
    ensure_task_ready(root, &task.id)?;
    let mut next = task.clone();
    next.task_runtime.result_explanation = reader.performer_result(expected)?;
    next.set_workflow_state(crate::coordinator::WorkflowState::Todo);
    next.task_runtime
        .set_status(crate::coordinator::RuntimeStatus::Failed);
    next.task_runtime.extra.insert(
        "retained_dispatch_recovery".into(),
        json!({"claim_id":task.task_runtime.claim_id,"receipt":receipt}),
    );
    next.task_runtime.last_error_origin = None;
    next.task_runtime.last_error_code = None;
    next.task_runtime.last_error_message = None;
    next.task_runtime.last_error = None;
    next.task_runtime.unmet_preconditions.clear();
    next.touch_state_changed(&crate::coordinator::helpers::now_iso_coordinator());
    crate::coordinator::state::replace_phase_task(&paths, &args, &task, &next)?;
    Ok(receipt)
}
