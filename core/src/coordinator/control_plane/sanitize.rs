use super::base::CoordinatorLog;
use crate::coordinator::helpers::{append_coordinator_event_with_severity, now_iso_coordinator};
use crate::coordinator::runtime::CoordinatorRunState;
use crate::coordinator::EventKind;
use crate::Result;
use std::path::Path;

pub(super) type SanitizeStepFailure = Option<&'static str>;

#[derive(Debug, Clone, Copy)]
pub(super) struct SanitizeOptions {
    pub(super) fetch_remote: bool,
    pub(super) fail_on_fetch_error: bool,
    pub(super) tag_abandoned: bool,
}

pub(super) async fn prepare_clean_worktree(
    worktree_path: &Path,
    base_branch: &str,
    options: SanitizeOptions,
) -> Result<SanitizeStepFailure> {
    if !crate::git::reset_hard_async(worktree_path, "HEAD").await? && !options.tag_abandoned {
        return Ok(Some("reset_hard_head"));
    }
    if !crate::git::clean_fd_async(worktree_path).await? && !options.tag_abandoned {
        return Ok(Some("clean_fd"));
    }
    // A plain checkout fails when the base branch is already checked out in
    // another worktree -- normally the operator's. Detach instead.
    //
    // There is deliberately no `git checkout -B` step here. `-B` overrides
    // git's "already used by worktree" guard and puts the same branch in two
    // worktrees at once, after which a commit in one silently moves the other's
    // HEAD, and ref-publication has to guess which checkout is authoritative.
    // Detaching reaches the same commit with none of that.
    // The worktree is moved onto the base commit by the `reset --hard
    // <base_branch>` below, after the fetch; detaching here only needs to get
    // HEAD off whatever branch it held.
    if !crate::git::checkout_detach_async(worktree_path).await? {
        return Ok(Some("checkout_base_branch"));
    }
    if options.fetch_remote {
        if !crate::git::git_remote_exists_async(worktree_path, "origin").await? {
            tracing::info!(
                "prepare_clean_worktree fetch skipped path={} base={} remote=origin reason=remote_missing",
                worktree_path.display(),
                base_branch
            );
        } else if !crate::git::fetch_housekeeping(worktree_path, "origin").await? {
            if options.fail_on_fetch_error {
                return Ok(Some("fetch_origin"));
            }
            tracing::warn!(
                "prepare_clean_worktree fetch failed but continuing path={} base={} remote=origin",
                worktree_path.display(),
                base_branch
            );
        }
    }
    if !crate::git::reset_hard_async(worktree_path, base_branch).await? {
        return Ok(Some("reset_hard_base_branch"));
    }
    if !options.tag_abandoned {
        if !crate::git::reset_hard_async(worktree_path, "HEAD").await? {
            return Ok(Some("reset_hard_head_final"));
        }
        if !crate::git::clean_fd_async(worktree_path).await? {
            return Ok(Some("clean_fd_final"));
        }
    }
    Ok(None)
}

pub(super) async fn sanitize_worktree_to_base(
    worktree_path: &Path,
    base_branch: &str,
) -> Result<Option<&'static str>> {
    prepare_clean_worktree(
        worktree_path,
        base_branch,
        SanitizeOptions {
            fetch_remote: true,
            fail_on_fetch_error: false,
            tag_abandoned: false,
        },
    )
    .await
}

fn append_worktree_orphan_cleaned_event(
    repo_root: &Path,
    task_id: &str,
    worktree_path: &Path,
    sanitize_step: &str,
) -> Result<()> {
    let run_id = crate::coordinator::helpers::ensure_coordinator_run_id();
    let now = now_iso_coordinator();
    let seq = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default() as u64;
    let path = worktree_path.to_string_lossy().to_string();
    let message = format!(
        "worktree orphan cleaned task={} path={} sanitize_step={}",
        task_id, path, sanitize_step
    );
    let payload = serde_json::json!({
        "schema_version": crate::coordinator::COORDINATOR_EVENT_SCHEMA_VERSION,
        "event_id": format!("evt-worktree_orphan_cleaned-{}-{}", task_id, seq),
        "run_id": run_id,
        "seq": seq,
        "ts": now,
        "source": "coordinator:native",
        "task_id": task_id,
        "type": EventKind::WorktreeOrphanCleaned,
        "phase": crate::coordinator::EventPhase::Dev,
        "status": "success",
        "severity": "info",
        "payload": {
            "message": message,
            "worktree_path": path,
            "sanitize_step": sanitize_step
        }
    });
    let project_paths = crate::ProjectPaths::from_root(repo_root);
    let _ = crate::coordinator_storage::append_event_sqlite(&project_paths, &payload)?;
    Ok(())
}

pub(super) fn maybe_rollback_new_worktree_on_sanitize_failure(
    repo_root: &Path,
    state: &mut CoordinatorRunState,
    task_id: &str,
    sanitize_step: &str,
    rollback: RollbackWorktreeOptions<'_>,
    logger: Option<&dyn CoordinatorLog>,
) -> bool {
    if !rollback.enabled || !rollback.was_newly_created {
        return false;
    }
    let Some(path) = rollback.path else {
        return false;
    };

    let path_key = path.to_string_lossy().to_string();
    state.last_session_activity_at.remove(&path_key);

    match crate::remove_worktree(repo_root, path, true) {
        Ok(()) => {
            let _ = append_worktree_orphan_cleaned_event(repo_root, task_id, path, sanitize_step);
            if let Some(log) = logger {
                let _ = log.note(format!(
                    "- worktree orphan cleaned task={} path={} sanitize_step={}",
                    task_id,
                    path.display(),
                    sanitize_step
                ));
            }
            true
        }
        Err(err) => {
            let msg = format!(
                "worktree orphan cleanup failed task={} path={} sanitize_step={} error={}",
                task_id,
                path.display(),
                sanitize_step,
                err
            );
            let _ = append_coordinator_event_with_severity(
                repo_root,
                EventKind::WorktreeOrphanCleanupFailed,
                task_id,
                "dev",
                "warning",
                &msg,
                "warning",
            );
            if let Some(log) = logger {
                let _ = log.note(format!("- {}", msg));
            }
            false
        }
    }
}
#[derive(Debug, Clone, Copy)]
pub(super) struct RollbackWorktreeOptions<'a> {
    pub(super) path: Option<&'a Path>,
    pub(super) was_newly_created: bool,
    pub(super) enabled: bool,
}
