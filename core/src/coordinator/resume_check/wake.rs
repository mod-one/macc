//! Automatic wake authority is limited to the exact stopped run and PRD.
//! The receipt lives with the task so a supervisor restart cannot lose it.
use crate::{
    config::{CoordinatorConfig, CoordinatorConfigResolved},
    coordinator::{
        decisions::digest,
        model::{Task, TaskRegistry},
    },
    coordinator_storage::{CoordinatorStoragePaths, SqliteStorage},
    ProjectPaths, Result,
};
use serde_json::{json, Value};
use std::path::Path;

const RELEASE: &str = "resume_check_release";

fn scope(root: &Path, prd: &Path, config: Option<&CoordinatorConfig>) -> Result<Option<Value>> {
    let storage = CoordinatorStoragePaths::from_project_paths(&ProjectPaths::from_root(root));
    if !storage.sqlite_path.is_file() {
        return Ok(None);
    }
    let Some(run) = SqliteStorage::new(storage).get_latest_coordinator_run()? else {
        return Ok(None);
    };
    if !matches!(run.status.as_str(), "blocked" | "failed" | "crashed") {
        return Ok(None);
    }
    Ok(Some(json!({"run":run.run_id, "epoch":run.epoch,
        "reference":CoordinatorConfigResolved::resolve(config).reference_branch,
        "prd":prd, "graph":digest(&super::binding::read_prd(prd)?)})))
}

fn receipt(scope: &Value, t: &Task) -> Value {
    json!({"scope": scope, "task":t.id, "state":t.state, "changed":t.state_changed_at,
        "checks":digest(&t.task_runtime.resume_checks),"phase":t.task_runtime.current_phase,
        "branch":t.branch(),"worker":t.worktree_path()})
}

pub(super) fn record(
    root: &Path,
    prd: &Path,
    config: Option<&CoordinatorConfig>,
    registry: &mut TaskRegistry,
    released: &[String],
) -> Result<()> {
    let Some(scope) = scope(root, prd, config)? else {
        return Ok(());
    };
    for task in &mut registry.tasks {
        if released.contains(&task.id)
            && !matches!(task.state.as_str(), "blocked" | "pending_approval")
        {
            let proof = receipt(&scope, task);
            task.task_runtime.extra.insert(RELEASE.into(), proof);
        }
    }
    if let Some(config) = config {
        crate::prd_queue::recovery::arm_observed_release(root, config)?;
    }
    Ok(())
}

pub(crate) fn ready(
    root: &Path,
    config: &CoordinatorConfig,
    registry: &TaskRegistry,
) -> Result<bool> {
    if !registry
        .tasks
        .iter()
        .any(|t| t.task_runtime.extra.contains_key(RELEASE))
    {
        return Ok(false);
    }
    let prd = crate::prd_queue::active_path(root, Some(config), None)?;
    let Some(scope) = scope(root, &prd, Some(config))? else {
        return Ok(false);
    };
    Ok(registry.tasks.iter().any(|t| {
        t.task_runtime
            .extra
            .get(RELEASE)
            .is_some_and(|r| *r == receipt(&scope, t))
    }))
}
