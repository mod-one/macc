//! The adapter closes its provider checkpoint before performer.sh stages and
//! commits the result. Only that claim's exact commit can bridge this gap.
use super::*;
use crate::coordinator::model::Task;
use crate::coordinator_storage::{CoordinatorStoragePaths, EventQuery, SqliteStorage};
use std::ops::ControlFlow;

pub(crate) const PUBLISHED: &str = "development_commit_published";

pub(super) fn verify(
    before: &Checkpoint,
    after: &Checkpoint,
    sha: &str,
    claim: &str,
    binding: &Value,
) -> Result<()> {
    let path = Path::new(&after.worktree);
    if before.reason != "invocation_finished"
        || before.phase != "dev"
        || before.role != "performer"
        || binding["owner"]["task_runtime"]["claim_id"] != claim
        || after.source_revision != sha
        || before.worktree_content_digest.is_empty()
        || before.validation["capture"]["resume_required"] == true
        || before.validation["committed_content_digest"]
            .as_str()
            .unwrap_or(&before.worktree_content_digest)
            != after.worktree_content_digest
        || !after.changed_files.is_empty()
        || super::super::dispatch::changed_fields(before, after)
            .iter()
            .any(|f| !matches!(f.as_str(), "source_revision" | "worktree_dirty_digest"))
        || git_state::text(path, &["show", "-s", "--format=%P", "HEAD"])? != before.source_revision
        || !git_state::git(path, &["status", "--porcelain", "-z"])?.is_empty()
    {
        return Err(error(format!("{CODE}: dev commit {sha} does not match the retained checkpoint {} and claim; inspect the retained changes",before.id)));
    }
    Ok(())
}

pub(crate) fn publish(root: &Path, task: &mut Task) -> Result<()> {
    let rt = &task.task_runtime;
    let (Some(claim), Some(run), Some(epoch), Some(worker), Some(branch)) = (
        rt.claim_id.as_deref(),
        rt.run_id.as_deref(),
        rt.coordinator_epoch,
        task.worktree_path(),
        task.branch(),
    ) else {
        return Ok(());
    };
    if rt.completion_kind.as_deref() != Some("success_with_changes")
        || rt.pid.is_some()
        || !matches!(rt.current_phase.as_deref(), Some("dev" | "review"))
        || (!task.is_active() && rt.reserved_review_attempts() == 0)
        || !root.join(".macc/state/coordinator.sqlite").is_file()
        || !crate::session_store::is_sqlite(root)?
    {
        return Ok(());
    }
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(
        &crate::ProjectPaths::from_root(root),
    ));
    let mut sha = None;
    storage.scan_events_newest_first(
        EventQuery {
            task_id: Some(&task.id),
            event_type: Some("commit_created"),
            ..Default::default()
        },
        |event| {
            if event.run_id.as_deref() == Some(run)
                && event.coordinator_epoch == Some(epoch)
                && event.claim_id.as_deref() == Some(claim)
                && event.phase.as_deref() == Some("dev")
                && event.status == "done"
                && event.source.starts_with("coordinator-worktree:")
            {
                sha = event.payload["sha"].as_str().map(str::to_owned);
            }
            ControlFlow::Break(())
        },
    )?;
    let Some(sha) = sha else { return Ok(()) };
    if task.last_commit() == Some(&sha)
        && rt
            .extra
            .get(PUBLISHED)
            .is_some_and(|p| p["revision"] == sha && p["claim"] == claim)
    {
        return Ok(());
    }
    let previous = {
        let _guard = lock(root)?;
        let (db, a) = db::active(root)?;
        if !ready(&db)? {
            return Ok(());
        }
        latest(&db, &a.project_id, &task.id, "performer")?
    };
    let Some(previous) = previous.filter(|c| c.phase == "dev") else {
        return Ok(());
    };
    if previous.worktree != worker
        || previous.branch != branch
        || crate::git::head_commit(Path::new(worker))? != sha
    {
        return Err(error(format!(
            "{CODE}: development commit {sha} no longer belongs to the retained worker"
        )));
    }
    let parent = git_state::text(Path::new(worker), &["show", "-s", "--format=%P", "HEAD"])?;
    if rt
        .extra
        .get("verified_handoff_owner")
        .is_some_and(|o| o["claim"] != claim || o["revision"] != parent || o["phase"] != "dev")
    {
        return Err(error(format!("{CODE}: development handoff owner changed")));
    }
    let id = if previous.source_revision == sha {
        if previous.reason != PUBLISHED {
            return Ok(());
        }
        if previous.validation["commit_claim"] != claim {
            return Err(error("Development commit claim changed"));
        }
        // The checkpoint may have committed just before process death.
        // Confirm that publication still describes the current worker.
        let preview = super::reconcile(root, &previous.id, None)?;
        if preview["validation_state"] != "verified"
            || preview["diagnostic"]["needs_context_update"] != false
        {
            return Err(error(format!(
                "{CODE}: worker changed after development publication"
            )));
        }
        previous.id
    } else {
        let result = super::reconcile_mode(
            root,
            &previous.id,
            None,
            ReconcileMode::Development(&sha, claim),
        )?;
        result["checkpoint"]
            .as_str()
            .ok_or_else(|| error("Missing published dev checkpoint"))?
            .to_owned()
    };
    let proof = json!({"parent":parent,"revision":sha,"claim":claim,"checkpoint":id});
    task.task_runtime.extra.insert(PUBLISHED.into(), proof);
    // The handoff proof describes the checkout before the dev invocation.
    if let Some(mut owner) = task.task_runtime.extra.remove("verified_handoff_owner") {
        task.task_runtime
            .extra
            .insert("previous_handoff_owner".into(), owner.clone());
        owner["revision"] = json!(sha);
        owner["checkpoint"] = json!(id);
        task.task_runtime
            .extra
            .insert("verified_handoff_owner".into(), owner);
    }
    if let Some(w) = task.worktree.as_mut() {
        w.last_commit = Some(sha);
    }
    Ok(())
}
