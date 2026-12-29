//! One automatic attempt to resolve a retained task's conflict with merged work.
//!
//! When a retained worktree no longer merges cleanly with its reference branch
//! (a sibling task merged changes to the same files), the task does not block
//! for a human straight away. It gets exactly one `fix` phase in its retained
//! worktree whose only job is to merge the reference and resolve the conflict.
//! The coordinator then verifies the result itself (reference merged, no
//! unmerged paths, no conflict markers) and requires a fresh independent
//! review before publication. A failed or unverified attempt, or a second
//! conflict, blocks the task for the operator as before.
use super::model::Task;
use crate::coordinator::EventKind;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

/// Runtime extra holding the attempt.
pub const KEY: &str = "retained_conflict_repair";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    /// Reference branch the retained work must integrate.
    pub reference: String,
    /// Reference commit at detection time.
    pub target: String,
    /// Recovery ref pinning the original retained content.
    pub backup: String,
    pub paths: Vec<String>,
    /// Phase to resume once the conflict is resolved.
    pub resume_phase: String,
    /// `repairing`, `resolved` or `failed`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

pub fn attempt(task: &Task) -> Option<Attempt> {
    serde_json::from_value(task.task_runtime.extra.get(KEY)?.clone()).ok()
}

/// The task is in its single automatic resolution phase.
pub fn repairing(task: &Task) -> bool {
    attempt(task).is_some_and(|a| a.status == "repairing")
}

fn git(path: &Path, args: &[&str]) -> Option<std::process::Output> {
    crate::git::run_git_output_mapped(path, args, "inspect retained conflict").ok()
}

fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Paths that conflict between two commits, computed without touching any worktree.
pub fn conflicting_paths(repo: &Path, ours: &str, theirs: &str) -> Option<Vec<String>> {
    let out = git(
        repo,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            ours,
            theirs,
        ],
    )?;
    match out.status.code() {
        Some(0) => Some(vec![]),
        // First line is the (conflicted) tree, then one path per line.
        Some(1) => Some(
            stdout(&out)
                .lines()
                .skip(1)
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect(),
        ),
        _ => None,
    }
}

/// Recognise a reconciliation conflict and describe it from its pinned backup.
pub fn detect(root: &Path, task: &Task, reference: &str, message: &str) -> Option<Attempt> {
    if !message.contains("Repair conflicts with retained task") {
        return None;
    }
    let backup = message
        .split_whitespace()
        .find(|w| w.starts_with("refs/macc/recovery/"))?
        .trim_end_matches(['.', ',', ';'])
        .to_string();
    let target = stdout(&git(
        root,
        &["rev-parse", "--verify", &format!("refs/heads/{reference}")],
    )?);
    let paths = conflicting_paths(root, &backup, &target)?;
    Some(Attempt {
        reference: reference.into(),
        target,
        backup,
        paths,
        resume_phase: super::retained_reconciliation::retained_phase(task).into(),
        status: "repairing".into(),
        detail: None,
    })
}

/// Start the single attempt. Returns why it cannot start when one was used.
pub fn start(task: &mut Task, attempt: Attempt) -> Result<(), String> {
    if let Some(previous) = self::attempt(task) {
        return Err(format!(
            "The automatic conflict-resolution attempt for this task was already used ({}{}); resolve the conflict manually.",
            previous.status,
            previous
                .detail
                .map(|d| format!(": {d}"))
                .unwrap_or_default()
        ));
    }
    let rt = &mut task.task_runtime;
    rt.extra.insert(KEY.into(), serde_json::json!(attempt));
    rt.current_phase = Some("fix".into());
    rt.set_status(super::RuntimeStatus::Idle);
    rt.clear_last_error_details();
    rt.last_error = None;
    rt.pid = None;
    task.set_workflow_state(super::WorkflowState::ChangesRequested);
    Ok(())
}

/// Instructions for the resolution phase.
pub fn prompt(task: &Task, tool: &str) -> Option<String> {
    let a = attempt(task).filter(|a| a.status == "repairing")?;
    Some(format!(
        "You are the assigned {tool} performer running inside a MACC worktree.\n\nMode: resolve conflict\nTask ID: {id}\n\n\
Task {id} has retained work that no longer merges with '{reference}': another task merged changes to the same files.\n\
Conflicting paths: {paths}\n\
Reference commit to integrate: {target}\n\
Original retained work (staged, unstaged and untracked) is pinned at {backup}.\n\n\
Instructions:\n\
1) Resolve the conflict only. Do not continue or extend this task's implementation.\n\
2) Commit the current retained work as-is (including untracked files the task created), then merge {target} into this branch.\n\
3) Resolve every conflict keeping BOTH sides: the merged task's changes on '{reference}' and this task's work. Read `git log -p {target} -- <path>` for the merged side's intent.\n\
4) Do not use reset --hard, clean, checkout -- or rebase; never drop either side's work.\n\
5) Build and run the tests for the conflicting areas, then commit the merge. Leave no conflict markers and no unmerged paths.\n\
6) If both sides cannot be kept, stop without committing a partial resolution and explain why.\n\
MACC verifies the merge itself and a fresh independent review follows; this attempt runs once.\n\
\nTask registry entry (JSON):\n{task_json}\n",
        id = task.id,
        reference = a.reference,
        paths = a.paths.join(", "),
        target = a.target,
        backup = a.backup,
        task_json = serde_json::to_string(task).unwrap_or_default(),
    ))
}

/// Coordinator-side verification of the resolved worktree.
pub fn verify(worktree: &Path, attempt: &Attempt) -> Result<(), String> {
    let merged = git(
        worktree,
        &["merge-base", "--is-ancestor", &attempt.target, "HEAD"],
    )
    .ok_or("cannot inspect the worktree")?;
    if !merged.status.success() {
        return Err(format!(
            "{} is not merged into the task branch",
            short(&attempt.target)
        ));
    }
    let unmerged = git(worktree, &["diff", "--name-only", "--diff-filter=U"])
        .map(|o| stdout(&o))
        .unwrap_or_default();
    if !unmerged.is_empty() {
        return Err(format!(
            "unmerged paths remain: {}",
            unmerged.replace('\n', ", ")
        ));
    }
    let marked: Vec<&str> = attempt
        .paths
        .iter()
        .map(String::as_str)
        .filter(|p| {
            std::fs::read_to_string(worktree.join(p)).is_ok_and(|text| {
                text.lines().any(|l| {
                    l.starts_with("<<<<<<< ") || l.starts_with(">>>>>>> ") || l == "======="
                })
            })
        })
        .collect();
    if !marked.is_empty() {
        return Err(format!("conflict markers remain in {}", marked.join(", ")));
    }
    Ok(())
}

fn short(id: &str) -> &str {
    id.get(..10).unwrap_or(id)
}

/// After the resolution phase: verify it, then resume the task's own phase
/// (behind a fresh independent review) or block for the operator.
pub fn after_fix(root: &Path, registry: &mut Value, task_id: &str) -> crate::Result<()> {
    let mut typed = super::model::TaskRegistry::from_value(registry)?;
    let Some(task) = typed.find_task_mut(task_id) else {
        return Ok(());
    };
    let Some(mut attempt) = attempt(task).filter(|a| a.status == "repairing") else {
        return Ok(());
    };
    // An interrupted phase (context refresh, tool unavailable) resumes the
    // same attempt; only a real outcome spends it.
    if ["native_context_refresh", "phase_tool_unavailable"]
        .iter()
        .any(|k| task.task_runtime.extra.contains_key(*k))
    {
        return Ok(());
    }
    let outcome = if task.state == "blocked" {
        Err(format!(
            "the resolution phase failed: {}",
            task.task_runtime
                .last_error_message
                .as_deref()
                .unwrap_or("no detail")
        ))
    } else {
        match task.worktree_path() {
            Some(path) => verify(Path::new(path), &attempt),
            None => Err("the task has no worktree".into()),
        }
    };
    let (status, severity, message) = match &outcome {
        Ok(()) => {
            attempt.status = "resolved".into();
            task.task_runtime.current_phase = Some(attempt.resume_phase.clone());
            task.task_runtime.extra.insert(
                "review_refresh_required".into(),
                serde_json::json!(
                    "Automatic conflict resolution requires a fresh independent review"
                ),
            );
            let head = task
                .worktree_path()
                .and_then(|p| git(Path::new(p), &["rev-parse", "HEAD"]))
                .map(|o| stdout(&o))
                .unwrap_or_default();
            task.task_runtime.extra.insert(
                super::repair_handoff::RESUME_KEY.into(),
                serde_json::json!({"base": head, "evidence": "Conflict with merged work resolved automatically and verified; resume the task"}),
            );
            let next = super::retained_reconciliation::resume_state(root, task);
            task.set_workflow_state(next);
            task.task_runtime.set_status(super::RuntimeStatus::Idle);
            task.task_runtime.clear_last_error_details();
            task.task_runtime.last_error = None;
            (
                "resolved",
                "info",
                format!(
                    "Conflict with merged work on {} resolved automatically and verified; {} resumes its {} phase after a fresh independent review.",
                    attempt.paths.join(", "),
                    task.id,
                    attempt.resume_phase
                ),
            )
        }
        Err(reason) => {
            attempt.status = "failed".into();
            attempt.detail = Some(reason.clone());
            let message = format!(
                "Automatic conflict resolution failed: {reason}. Original work at {}. Resolve the conflict on {} manually, then unblock the task.",
                attempt.backup,
                attempt.paths.join(", ")
            );
            task.set_workflow_state(super::WorkflowState::Blocked);
            task.task_runtime.set_status(super::RuntimeStatus::Idle);
            task.task_runtime
                .set_last_error_details("E901", "worktree_ownership", &message);
            ("failed", "blocking", message)
        }
    };
    task.task_runtime
        .extra
        .insert(KEY.into(), serde_json::json!(attempt));
    let _ = super::helpers::append_coordinator_event_with_severity(
        root,
        EventKind::ConflictRepair,
        task_id,
        "fix",
        status,
        &message,
        severity,
    );
    *registry = typed.to_value()?;
    Ok(())
}

/// Read-only early warning: after `merged` lands on `reference`, report every
/// parked task whose retained work now conflicts with it. Nothing is changed:
/// the conflict is handled when the parked task resumes.
pub fn warn_parked_conflicts(root: &Path, registry: &Value, merged: &str) {
    let Ok(typed) = super::model::TaskRegistry::from_value(registry) else {
        return;
    };
    for task in &typed.tasks {
        let parked = matches!(task.state.as_str(), "todo" | "blocked")
            && task.has_worktree_attached()
            && !task
                .task_runtime
                .pid
                .is_some_and(super::helpers::is_pid_running);
        if task.id == merged || !parked {
            continue;
        }
        let (Some(path), reference) = (task.worktree_path(), task.base_branch("main")) else {
            continue;
        };
        let path = Path::new(path);
        let Some(content) = crate::git::worktree_content_tree(path).ok() else {
            continue;
        };
        let Some(head) = git(path, &["rev-parse", "HEAD"]).map(|o| stdout(&o)) else {
            continue;
        };
        // A dangling snapshot commit of the full content; no ref is created.
        let Some(snapshot) = git(
            path,
            &["commit-tree", &content, "-p", &head, "-m", "conflict probe"],
        )
        .filter(|o| o.status.success())
        .map(|o| stdout(&o)) else {
            continue;
        };
        let Some(paths) = conflicting_paths(root, &snapshot, &format!("refs/heads/{reference}"))
        else {
            continue;
        };
        if paths.is_empty() {
            continue;
        }
        let used = attempt(task).is_some();
        let _ = super::helpers::append_coordinator_event_with_severity(
            root,
            EventKind::RetainedConflictDetected,
            &task.id,
            "merge",
            "warning",
            &format!(
                "Retained work of {} now conflicts with merged {merged} on {}. {}",
                task.id,
                paths.join(", "),
                if used {
                    "Its automatic resolution attempt was already used; it will block for you when it resumes."
                } else {
                    "It gets one automatic resolution attempt when it resumes."
                }
            ),
            "warning",
        );
    }
}

#[cfg(test)]
#[path = "conflict_repair_tests.rs"]
mod tests;
