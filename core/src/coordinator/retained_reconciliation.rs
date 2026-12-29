//! Task-local reconciliation failures must not abort the coordinator refresh loop.
use super::{
    decisions::PublishedPrd, model::Task, repair_handoff::checkout, RuntimeStatus, WorkflowState,
};
use crate::coordinator::EventKind;
use std::path::Path;

const ERROR_KEY: &str = "retained_reconciliation_error";
/// Fingerprint of the inputs of the last failed reconciliation.
const INPUTS_KEY: &str = "retained_reconciliation_inputs";
const ATTEMPTS_KEY: &str = "retained_reconciliation_attempts";

fn clear_failure(task: &mut Task) {
    for key in [ERROR_KEY, INPUTS_KEY, ATTEMPTS_KEY] {
        task.task_runtime.extra.remove(key);
    }
}

/// Older versions charged refresh attempts before checkout, then replaced
/// the lock diagnostic with a generic budget message. The saved reconciliation
/// failure still identifies those attempts even after that replacement.
pub(crate) fn discard_cached_checkout_wait(task: &mut Task) -> bool {
    let cached = task
        .task_runtime
        .extra
        .get(ERROR_KEY)
        .and_then(serde_json::Value::as_str)
        .is_some_and(checkout::legacy_wait);
    if cached {
        clear_failure(task);
    }
    cached
}

/// Git contention never spends a phase, repair or decision-refresh attempt.
/// Keep the interrupted invocation binding so the next sync can finish it.
pub(crate) fn defer_checkout(task: &mut Task, cause: &crate::MaccError) {
    task.set_workflow_state(WorkflowState::Blocked);
    let rt = &mut task.task_runtime;
    let message = cause.to_string();
    rt.set_status(RuntimeStatus::Idle);
    rt.clear_last_error_details();
    rt.extra.remove("native_context_refresh");
    rt.last_error = Some(message.clone());
    rt.set_last_error_details("E903", "retained_checkout", message);
    clear_failure(task);
}

/// Complete Git inputs identify a deterministic conflict on the first failure.
/// If Git cannot produce a tree, bound attempts against the remaining evidence
/// (including an absent reference) without charging checkpoint recovery.
fn failure_inputs(
    root: &Path,
    task: &Task,
    reference: &str,
    published_prd: Option<&PublishedPrd>,
    allow_conflict_repair: bool,
) -> (String, u64) {
    use super::repair_handoff::{git, reconcile_inputs};
    let (stamp, limit) = match reconcile_inputs(root, task, reference) {
        Some(trees) => (trees, 1),
        None => {
            let target = git(
                root,
                &["rev-parse", "--verify", &format!("refs/heads/{reference}")],
            )
            .ok();
            let evidence = crate::session_store::checkpoints::recovery::retry_inputs(root, task);
            (super::decisions::digest(&(target, evidence)), 3)
        }
    };
    let branch = task
        .worktree_path()
        .and_then(|path| crate::git::current_branch(Path::new(path)).ok());
    let journal = std::fs::read(super::worktree_recovery::journal_path(root, &task.id)).ok();
    let fingerprint = super::decisions::digest(&(
        reference,
        stamp,
        task.worktree_path(),
        task.branch(),
        branch,
        &task.task_runtime.claim_id,
        task.current_phase(),
        journal,
        published_prd.map(PublishedPrd::commit),
        allow_conflict_repair,
    ));
    (fingerprint, limit)
}

fn failures(task: &Task, inputs: &str) -> u64 {
    let extra = &task.task_runtime.extra;
    if extra.get(INPUTS_KEY).and_then(serde_json::Value::as_str) != Some(inputs) {
        return 0;
    }
    extra
        .get(ATTEMPTS_KEY)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_default()
}

pub(crate) fn cached_failure(
    root: &Path,
    task: &Task,
    reference: &str,
    published_prd: Option<&PublishedPrd>,
) -> bool {
    if task.workflow_state() != Some(WorkflowState::Blocked)
        || task.task_runtime.last_error_origin.as_deref() != Some("worktree_ownership")
        || !task.task_runtime.extra.contains_key(ERROR_KEY)
        || checkout::busy(task).is_some()
    {
        return false;
    }
    let (inputs, limit) = failure_inputs(root, task, reference, published_prd, true);
    failures(task, &inputs) >= limit
}

pub(crate) fn reconcile(
    root: &Path,
    task: &mut Task,
    reference: &str,
    published_prd: Option<&PublishedPrd>,
    allow_conflict_repair: bool,
) -> Option<String> {
    // Only durable conflicts can be suppressed by equal Git inputs. A legacy
    // scratch lock is not part of the candidate and is never reused.
    discard_cached_checkout_wait(task);
    if let Some(cause) = checkout::busy(task) {
        defer_checkout(task, &cause);
        return None;
    }
    let (inputs, limit) =
        failure_inputs(root, task, reference, published_prd, allow_conflict_repair);
    let count = failures(task, &inputs);
    if task.workflow_state() == Some(WorkflowState::Blocked)
        && task.task_runtime.extra.contains_key(ERROR_KEY)
        && count >= limit
    {
        return None;
    }
    match super::repair_handoff::reconcile_task_from(
        root,
        task,
        reference,
        None,
        published_prd,
        |_| Ok(()),
    ) {
        Ok(base) => {
            clear_failure(task);
            Some(base)
        }
        Err(error) if crate::session_store::checkpoints::capture_wait(&error) => {
            // A capture can start after checkpoint refresh and before the Git
            // handoff. Never memoize that race as a conflict with this tree.
            if allow_conflict_repair && task.task_runtime.extra.contains_key("decision_wait") {
                task.set_workflow_state(WorkflowState::Blocked);
                super::decisions::record_refresh_failure(task, &error);
            } else {
                defer_checkout(task, &error);
            }
            None
        }
        Err(error) if checkout::temporary(&error) => {
            defer_checkout(task, &error);
            None
        }
        Err(error) => {
            let actual = task
                .worktree_path()
                .and_then(|p| crate::git::current_branch(std::path::Path::new(p)).ok())
                .unwrap_or_else(|| "unavailable".into());
            let journal = super::worktree_recovery::journal_path(root, &task.id);
            let mut message = format!("{error}; task={} phase={} path={} claim={} expected_branch={} actual_branch={}; original work retained{}",task.id,task.task_runtime.current_phase.as_deref().unwrap_or("run"),task.worktree_path().unwrap_or("-"),task.task_runtime.claim_id.as_deref().unwrap_or("-"),task.branch().unwrap_or("-"),actual,if journal.exists(){format!("; recovery_journal={}",journal.display())}else{String::new()});
            // A conflict with merged work gets one automatic resolution phase
            // instead of blocking for the operator straight away.
            if allow_conflict_repair {
                if let Some(attempt) =
                    super::conflict_repair::detect(root, task, reference, &message)
                {
                    let paths = attempt.paths.join(", ");
                    match super::conflict_repair::start(task, attempt) {
                        Ok(()) => {
                            clear_failure(task);
                            let _ = super::helpers::append_coordinator_event_with_severity(
                                root,
                                EventKind::ConflictRepair,
                                &task.id,
                                "fix",
                                "started",
                                &format!("Retained work conflicts with merged work on {paths}; starting one automatic resolution attempt before asking you."),
                                "info",
                            );
                            return None;
                        }
                        Err(why) => message = format!("{message}. {why}"),
                    }
                }
            }
            // Compare without volatile parts (hashes, ref names): the same
            // conflict reported twice is one event.
            let changed = task
                .task_runtime
                .extra
                .get(ERROR_KEY)
                .and_then(serde_json::Value::as_str)
                .map(super::loop_breaker::normalize)
                != Some(super::loop_breaker::normalize(&message));
            task.set_workflow_state(WorkflowState::Blocked);
            task.task_runtime.set_status(RuntimeStatus::Idle);
            task.task_runtime.clear_last_error_details();
            task.task_runtime.extra.remove("native_context_refresh");
            task.task_runtime.last_error = Some(message.clone());
            task.task_runtime
                .set_last_error_details("E901", "worktree_ownership", &message);
            task.task_runtime
                .extra
                .insert(ERROR_KEY.into(), serde_json::json!(message));
            let count = count.saturating_add(1).min(limit);
            let extra = &mut task.task_runtime.extra;
            extra.insert(INPUTS_KEY.into(), serde_json::json!(inputs));
            extra.insert(ATTEMPTS_KEY.into(), serde_json::json!(count));
            if changed {
                tracing::warn!(task_id=%task.id,phase=?task.task_runtime.current_phase,error=%error,"Retained task reconciliation blocked; unrelated tasks remain eligible");
                let _ = super::helpers::append_coordinator_event_with_severity(
                    root,
                    EventKind::TaskBlocked,
                    &task.id,
                    task.task_runtime.current_phase.as_deref().unwrap_or("run"),
                    super::worktree_roles::OWNERSHIP_CODE,
                    &message,
                    "blocking",
                );
            }
            None
        }
    }
}

fn has_interrupted_invocation(task: &Task) -> bool {
    let rt = &task.task_runtime;
    rt.current_phase.as_deref() != Some("merge")
        && rt.extra.contains_key("decision_wait")
        && (matches!(
            rt.last_error_origin.as_deref(),
            Some("decisions" | "retained_checkout" | "worktree_ownership")
        ) || (rt.last_error_origin.as_deref() == Some("decision_context_refresh")
            && rt.extra.contains_key("checkpoint_previous_decision"))
            || (rt.last_error_origin.as_deref() == Some("precondition")
                && rt.extra.contains_key("suspended_phase")
                && super::phase_diagnostics::decision_wait_id(task).is_some()))
}

/// Native invocation pins identify the interrupted phase when current_phase still names its predecessor.
fn interrupted_phase(task: &Task) -> Option<&str> {
    let rt = &task.task_runtime;
    has_interrupted_invocation(task).then_some(())?;
    rt.extra
        .get("suspended_phase")
        .or_else(|| rt.extra.get("decision_context"))
        .and_then(|v| v["phase"].as_str())
        .filter(|p| matches!(*p, "dev" | "test" | "fix" | "review"))
}

pub(crate) fn retained_phase(task: &Task) -> &str {
    interrupted_phase(task)
        .or(task.task_runtime.current_phase.as_deref())
        .unwrap_or("dev")
}

/// A repaired validation/publication failure must not restart implementation.
pub fn resume_state(root: &Path, task: &mut Task) -> WorkflowState {
    if has_interrupted_invocation(task) {
        if let Some(phase) = interrupted_phase(task) {
            task.task_runtime.current_phase = Some(phase.to_owned());
        }
        if let Some(receipt) = task.task_runtime.extra.remove("suspended_phase") {
            task.task_runtime
                .extra
                .insert("previous_suspended_phase".into(), receipt);
        }
    }
    match task.task_runtime.current_phase.as_deref() {
        Some("fix") => {
            task.task_runtime.extra.insert(
                "suspended_fix_review_required".into(),
                serde_json::json!(true),
            );
            WorkflowState::ChangesRequested
        }
        Some("test" | "testing") => WorkflowState::InProgress,
        Some("review") => {
            task.task_runtime.extra.insert(
                "review_refresh_required".into(),
                serde_json::json!("Retained review requires fresh independent validation"),
            );
            WorkflowState::Testing
        }
        Some("merge") => match super::decisions::merge_ready(root, &task.id) {
            Ok(()) => WorkflowState::PrOpen,
            Err(error) => {
                task.task_runtime.extra.insert(
                    "review_refresh_required".into(),
                    serde_json::json!(error.to_string()),
                );
                WorkflowState::Testing
            }
        },
        _ => WorkflowState::Todo,
    }
}

#[cfg(test)]
#[path = "retained_reconciliation_tests.rs"]
mod tests;
