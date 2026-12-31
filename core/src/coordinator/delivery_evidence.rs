//! Reconcile the active PRD's durable deliveries before any performer is dispatched.
use crate::config::CoordinatorConfig;
use crate::coordinator::control_plane::CoordinatorLog;
use crate::coordinator::model::{Task, TaskRegistry};
use crate::coordinator::types::CoordinatorEnvConfig;
use crate::{ProjectPaths, Result};
use std::path::Path;

pub fn reconcile_before_dispatch(
    root: &Path,
    prd: &Path,
    config: Option<&CoordinatorConfig>,
    env: &CoordinatorEnvConfig,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<()> {
    let paths = ProjectPaths::from_root(root);
    crate::coordinator_storage::CoordinatorReader::with_command(&paths, config, env, || {
        use crate::service::coordinator_workflow::{prepare_history, sync_history_at};
        let reader = crate::coordinator_storage::CoordinatorReader::for_project(&paths)?;
        let tip = prepare_history(&paths, config, env, &reader)?;
        crate::coordinator::control_plane::sync_registry_from_prd_native(root, prd, logger)?;
        sync_history_at(&paths, &reader, &tip, logger)?;
        crate::coordinator::resume_check::replay_at_startup(root, prd, config, env)
    })
}

/// Hold the same fence as the authoritative approval writer through publication.
pub(crate) fn publication_lock(root: &Path) -> Result<crate::fs_lock::AdvisoryLock> {
    use crate::coordinator_storage::{CoordinatorStoragePaths, SqliteStorage};

    if let Some(lock) = super::decisions::publication_lock(root)? {
        return Ok(lock);
    }
    let paths = CoordinatorStoragePaths::from_project_paths(&ProjectPaths::from_root(root));
    SqliteStorage::new(paths).gate_decision_lock()
}

/// Check the whole publication against one view of the current approvals.
/// A sibling in the same candidate cannot satisfy a prerequisite.
pub(super) fn check_publication<'a>(
    root: &Path,
    registry: &TaskRegistry,
    base_sha: &str,
    ids: impl IntoIterator<Item = &'a str>,
    review_skipped_at_limit: bool,
) -> Result<()> {
    let mut current = super::approval::delivery_view(root, registry, base_sha)?;
    if registry
        .tasks
        .iter()
        .any(|task| !task.dependencies.is_empty())
    {
        let history = crate::commit_completion::history::DeliveryIndex::at(root, base_sha)?;
        let revoked = super::commit_reconciler::revoked_at(&current, &history);
        if !revoked.is_empty() {
            super::commit_reconciler::withdraw_deliveries(
                current.to_mut(),
                &revoked,
                &super::helpers::now_iso_coordinator(),
            );
        }
    }
    let satisfied = super::task_selector::effective_dependency_ids(
        &current,
        current.external_merged_task_ids.iter(),
    );
    for id in ids {
        let task = current
            .find_task(id)
            .ok_or_else(|| crate::MaccError::Validation(format!("Unknown delivery task {id}")))?;
        if task.is_human_approval_gate()
            || task.manual_review_held()
            || !task.external_block_is_cleared()
        {
            return Err(crate::MaccError::Validation(format!(
                "Task {id} requires operator clearance"
            )));
        }
        if let Some(dep) = super::task_selector::unmet_dependency(task, &satisfied) {
            let state = current
                .find_task(dep)
                .map_or("undelivered", |t| t.state.as_str());
            return Err(crate::MaccError::Validation(format!(
                "Task {id} cannot be published until dependency {dep} is satisfied (state={state})"
            )));
        }
        super::decisions::check_merge_receipt(root, id, review_skipped_at_limit)?;
    }
    Ok(())
}

/// Link a verified no-change completion to the commit already published on its base.
pub fn attach_reference_commit(task: &mut Task, root: &Path, reference: &str) -> Result<()> {
    if let Some(sha) = crate::git::latest_commit_with_task_trailer(root, reference, &task.id)? {
        task.ensure_runtime()
            .extra
            .insert("completion_commit_sha".into(), sha.clone().into());
        if let Some(worktree) = task.worktree.as_mut() {
            worktree.last_commit = Some(sha);
        }
    }
    Ok(())
}

pub fn attach_reference_completion(
    value: &mut serde_json::Value,
    id: &str,
    root: &Path,
    reference: &str,
) -> Result<()> {
    let mut registry = crate::coordinator::model::TaskRegistry::from_value(value)?;
    if let Some(task) = registry.find_task_mut(id).filter(|task| task.is_merged()) {
        attach_reference_commit(task, root, reference)?;
        *value = registry.to_value()?;
    }
    Ok(())
}

/// A retry may acknowledge an existing delivery, never publish an unreviewed tip.
/// Bind the registry proof to both the exact local branch and the task on its base.
pub(crate) fn retained_tip_delivered(
    root: &Path,
    task: &Task,
    branch: &str,
    base: &str,
) -> Result<bool> {
    let Some(proof) = task
        .task_runtime
        .extra
        .get("completion_commit_sha")
        .and_then(serde_json::Value::as_str)
    else {
        return Ok(false);
    };
    if branch == base
        || crate::git::resolve_ref(root, &format!("refs/heads/{branch}")).as_deref() != Some(proof)
    {
        return Ok(false);
    }
    if let Some(path) = task
        .worktree_path()
        .or(task.task_runtime.last_worktree_path.as_deref())
    {
        let path = root.join(path);
        if !path.is_dir()
            || crate::git::current_branch(&path)? != branch
            || crate::git::head_commit(&path)? != proof
            || !crate::git::status_porcelain(&path)?.is_empty()
        {
            return Ok(false);
        }
    }
    if crate::git::latest_commit_with_task_trailer(root, base, &task.id)?.as_deref() != Some(proof)
    {
        return Ok(false);
    }
    crate::coordinator::decisions::merge_ready(root, &task.id)?;
    Ok(true)
}
