//! Deterministic reconciliation of task state from git commit history.
//!
//! Scans commits on the reference branch for MACC task ID tags (see
//! [`crate::commit_message`]) and transitions matching tasks that are still
//! `todo`, `claimed`, `in_progress`, `pr_open`, `changes_requested`, or
//! `queued` to `merged`.
//!
//! This module is pure business logic — no CLI, no UI.

use crate::commit_message;
use crate::coordinator::model::{GateVerdict, TaskRegistry};
use crate::coordinator::WorkflowState;
use crate::git;
use crate::{MaccError, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

use crate::commit_completion::history::{DeliveryHistory, DeliveryIndex};
pub(crate) use crate::git::history::read_commit_range_at;
pub use crate::git::history::GitCommitInfo;

/// Describes one task whose state was (or would be) reconciled.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconciledTask {
    pub task_id: String,
    pub previous_state: String,
    pub new_state: String,
    pub matched_commit_sha: String,
    pub matched_commit_subject: String,
}

/// Result of a reconciliation pass.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReconcileReport {
    /// Tasks that were transitioned to `merged`.
    pub reconciled: Vec<ReconciledTask>,
    /// Task IDs found in commits but already in a terminal state.
    pub already_done: Vec<String>,
    /// Task IDs found in commits that are **not in the current registry** —
    /// typically tasks delivered in earlier PRD lots. The dispatcher consults
    /// the same git history to satisfy cross-lot dependency edges; listing
    /// them here makes that recognition observable in sync output.
    #[serde(default)]
    pub external_committed_ids: Vec<String>,
    /// Previously usable task evidence withdrawn by the specified Git revert.
    #[serde(default)]
    pub invalidated: BTreeMap<String, String>,
    /// An ambiguous history must be reviewed before any task can be reconciled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_required: Option<String>,
    /// Number of commits scanned.
    pub commits_scanned: usize,
    /// Durable agent gate decisions; human approvals are never restored from tags.
    #[serde(default)]
    pub completion_verdicts: BTreeMap<String, GateVerdict>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncBranchStatus {
    Merged,
    MergeFailed,
    SkippedNoTaskTags,
    SkippedTaskState,
}

impl SyncBranchStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncBranchStatus::Merged => "merged",
            SyncBranchStatus::MergeFailed => "merge_failed",
            SyncBranchStatus::SkippedNoTaskTags => "skipped_no_task_tags",
            SyncBranchStatus::SkippedTaskState => "skipped_task_state",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncBranchResult {
    pub branch: String,
    pub discovered_task_ids: Vec<String>,
    pub merged_task_ids: Vec<String>,
    pub status: SyncBranchStatus,
    pub detail: Option<String>,
}

// ---------------------------------------------------------------------------
// Git log reader
// ---------------------------------------------------------------------------

/// Resolve local branch names and read commits in `base..head` (or all commits on `head` if base is None).
///
/// Uses `git log --format` with a NUL-delimited format to handle multi-line
/// commit messages reliably.
pub fn read_commit_range(
    repo_root: &Path,
    base: Option<&str>,
    head: &str,
) -> Result<Vec<GitCommitInfo>> {
    let head = git::LocalBranchTip::resolve(repo_root, head)?;
    let base = base
        .map(|name| git::LocalBranchTip::resolve(repo_root, name))
        .transpose()?;
    read_commit_range_at(
        repo_root,
        base.as_ref().map(|tip| tip.sha.as_str()),
        &head.sha,
    )
}

// ---------------------------------------------------------------------------
// Reconciliation engine
// ---------------------------------------------------------------------------

/// States eligible for reconciliation (not yet done).
fn is_reconcilable_state(state: &str) -> bool {
    matches!(
        state,
        "todo" | "claimed" | "in_progress" | "pr_open" | "changes_requested" | "queued"
    )
}

/// States that mean the task is already done.
fn is_terminal_state(state: &str) -> bool {
    matches!(state, "merged" | "abandoned")
}

/// Discover every MACC task ID that appears in the commit history of `head_ref`.
///
/// Scans `git log <head_ref>` for commits whose message carries either the
/// `[macc:task <id>]` trailer or a structured `<type>: <id> - <title>` subject,
/// and returns the resulting set. Unknown local branches are errors.
///
/// Use this to recognise dependencies on tasks delivered in earlier PRD lots:
/// such tasks are not in the current registry's `tasks` array, but their
/// commits live on the reference branch and should satisfy dependency edges.
pub fn discover_committed_task_ids(repo_root: &Path, head_ref: &str) -> Result<HashSet<String>> {
    let tip = git::LocalBranchTip::resolve(repo_root, head_ref)?;
    Ok(DeliveryIndex::at(repo_root, &tip.sha)?
        .ids
        .iter()
        .cloned()
        .collect())
}

fn revoked_proofs(
    registry: &TaskRegistry,
    mut revoked: BTreeMap<String, String>,
    withdrawn: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    if withdrawn.is_empty() {
        return revoked;
    }
    // A replacement may have landed between two syncs. Re-evaluate the
    // old receipt and its verdict instead of treating it as already done.
    for task in registry.tasks.iter().filter(|task| task.is_merged()) {
        if let Some(undo) = task
            .task_runtime
            .extra
            .get("completion_commit_sha")
            .and_then(serde_json::Value::as_str)
            .and_then(|sha| withdrawn.get(sha))
        {
            revoked.insert(task.id.clone(), undo.clone());
        }
    }
    revoked
}

pub(super) fn revoked_at(
    registry: &TaskRegistry,
    index: &DeliveryIndex,
) -> BTreeMap<String, String> {
    revoked_proofs(registry, index.invalidated.clone(), &index.withdrawn)
}

/// Only remove explicitly revoked IDs. External approvals may have no Git trailer.
pub(crate) fn refresh_dependency_evidence(
    root: &Path,
    branch: &str,
    registry: &mut TaskRegistry,
) -> Result<()> {
    let tip = git::LocalBranchTip::resolve(root, branch)?;
    let index = DeliveryIndex::at(root, &tip.sha)?;
    let revoked = revoked_at(registry, &index);
    withdraw_deliveries(registry, &revoked, &super::helpers::now_iso_coordinator());
    if registry.external_merged_task_ids.is_empty() {
        let local: HashSet<_> = registry.tasks.iter().map(|task| task.id.as_str()).collect();
        registry.external_merged_task_ids.extend(
            index
                .ids
                .iter()
                .filter(|id| !local.contains(id.as_str()))
                .cloned(),
        );
    }
    Ok(())
}

// Releasing a worker does not release its outstanding review or decision obligations.
fn requires_phase_validation(task: &crate::coordinator::model::Task) -> bool {
    task.task_runtime.extra.contains_key("decision_context")
        || task.task_runtime.extra.contains_key("decision_wait")
        || task.task_runtime.retained_review.is_some()
}

/// Compares task IDs found in commits against the registry and produces
/// a report of tasks to transition.
pub fn reconcile(registry: &TaskRegistry, commits: &[GitCommitInfo]) -> ReconcileReport {
    let history = match DeliveryHistory::analyze(commits) {
        Ok(history) => history,
        Err(error) => {
            return ReconcileReport {
                commits_scanned: commits.len(),
                verification_required: Some(error),
                ..Default::default()
            }
        }
    };
    let mut report = ReconcileReport {
        commits_scanned: commits.len(),
        invalidated: revoked_proofs(registry, history.invalidated, &history.withdrawn),
        ..Default::default()
    };
    let mut commit_tasks = BTreeMap::new();
    for (id, commit) in history.deliveries {
        commit_tasks.entry(id.clone()).or_insert(commit);
        let parsed = commit_message::parse(&commit.full_message);
        if let Some(verdict) = parsed.tags.get("gate_verdict") {
            if let Ok(verdict) = verdict.parse::<GateVerdict>() {
                report.completion_verdicts.entry(id).or_insert(verdict);
            }
        }
    }
    let mut registry = std::borrow::Cow::Borrowed(registry);
    if !report.invalidated.is_empty() {
        withdraw_deliveries(
            registry.to_mut(),
            &report.invalidated,
            &super::helpers::now_iso_coordinator(),
        );
    }
    let registry = registry.as_ref();
    let tasks: BTreeMap<_, _> = registry.tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    for (task_id, commit) in &commit_tasks {
        let Some(task) = tasks.get(task_id.as_str()) else {
            // Task ID is in commit history but not in the current registry.
            // This is the cross-lot case: a prior PRD lot delivered the task
            // and merged it onto the reference branch. Record it so the
            // dispatcher's external dependency-resolution path is visible to
            // operators inspecting sync output.
            report.external_committed_ids.push(task_id.clone());
            continue;
        };
        if task.is_human_approval_gate()
            || requires_phase_validation(task)
            || task.manual_review_held()
            || !task.external_block_is_cleared()
        {
            continue;
        }
        let current_state = &task.state;
        if is_terminal_state(current_state) {
            report.already_done.push(task_id.clone());
            continue;
        }
        if is_reconcilable_state(current_state) {
            report.reconciled.push(ReconciledTask {
                task_id: task_id.clone(),
                previous_state: current_state.clone(),
                new_state: WorkflowState::Merged.as_str().to_string(),
                matched_commit_sha: commit.sha.clone(),
                matched_commit_subject: commit.subject.clone(),
            });
        }
    }

    // Already published history may contain a complete dependency chain in
    // any order. Only admitted deliveries can unlock another task.
    let mut satisfied = super::task_selector::effective_dependency_ids(
        registry,
        registry
            .external_merged_task_ids
            .iter()
            .chain(&report.external_committed_ids),
    );
    let mut pending = std::mem::take(&mut report.reconciled);
    while !pending.is_empty() {
        let before = satisfied.len();
        let (ready, deferred): (Vec<_>, Vec<_>) = pending.into_iter().partition(|entry| {
            super::task_selector::unmet_dependency(tasks[entry.task_id.as_str()], &satisfied)
                .is_none()
        });
        for entry in ready {
            let task = tasks[entry.task_id.as_str()];
            if task.gate.as_ref().is_none_or(|gate| {
                report.completion_verdicts.get(&task.id) == Some(&gate.required_verdict)
            }) {
                satisfied.insert(task.id.clone());
            }
            report.reconciled.push(entry);
        }
        if before == satisfied.len() {
            break;
        }
        pending = deferred;
    }
    report
}

/// History and startup recovery must not reuse approvals cached before a
/// subject revision changed.
pub(crate) fn reconcile_reference(
    root: &Path,
    registry: &TaskRegistry,
    commits: &[GitCommitInfo],
) -> Result<ReconcileReport> {
    let Some(tip) = commits.first() else {
        return Ok(ReconcileReport::default());
    };
    let current = super::approval::delivery_view(root, registry, &tip.sha)?;
    let report = reconcile(&current, commits);
    if let Some(reason) = &report.verification_required {
        return Err(MaccError::Validation(reason.clone()));
    }
    Ok(report)
}

/// A Git revert withdraws delivery credit, never an operator block or a live assignment.
pub(crate) fn withdraw_deliveries(
    registry: &mut TaskRegistry,
    invalidated: &BTreeMap<String, String>,
    now: &str,
) -> bool {
    let mut changed = false;
    for id in invalidated.keys() {
        changed |= registry.external_merged_task_ids.remove(id);
        if let Some(task) = registry
            .find_task_mut(id)
            .filter(|task| task.is_merged() && !task.is_human_approval_gate())
        {
            task.set_workflow_state(WorkflowState::Todo);
            task.touch_state_changed(now);
            task.task_runtime.gate_verdict = None;
            task.task_runtime.extra.remove("completion_commit_sha");
            task.task_runtime.extra.remove("sync_publication_sha");
            changed = true;
        }
    }
    changed
}

/// Apply the reconciliation report to a mutable task registry.
///
/// Transitions reconciled tasks to `merged` and clears their assignment.
/// Also persists `external_committed_ids` into
/// `registry.external_merged_task_ids` so the dispatcher can satisfy
/// cross-PRD dependency edges on later cycles without re-scanning git.
pub fn apply_reconcile_report(registry: &mut TaskRegistry, report: &ReconcileReport, now: &str) {
    withdraw_deliveries(registry, &report.invalidated, now);
    apply_deliveries(registry, report, now);
    registry.recompute_resource_locks(now);
}

fn apply_deliveries(registry: &mut TaskRegistry, report: &ReconcileReport, now: &str) {
    // Merge (do not replace) the persisted external set. Multiple sync runs
    // across the lifetime of a project accumulate prior-lot deliveries.
    registry
        .external_merged_task_ids
        .extend(report.external_committed_ids.iter().cloned());

    let reconciled_ids: BTreeSet<&str> = report
        .reconciled
        .iter()
        .map(|r| r.task_id.as_str())
        .collect();

    for task in &mut registry.tasks {
        if reconciled_ids.contains(task.id.as_str()) {
            task.state = WorkflowState::Merged.as_str().to_string();
            task.updated_at = Some(now.to_string());
            task.state_changed_at = Some(now.to_string());
            if let Some(evidence) = report
                .reconciled
                .iter()
                .find(|entry| entry.task_id == task.id)
            {
                task.task_runtime.extra.insert(
                    "completion_commit_sha".into(),
                    evidence.matched_commit_sha.clone().into(),
                );
            }
            if !task.is_human_approval_gate() {
                if let Some(verdict) = report.completion_verdicts.get(&task.id) {
                    task.task_runtime.gate_verdict = Some(*verdict);
                }
            }
            task.clear_assignment();
            // Reset runtime to idle
            task.task_runtime.status = Some("idle".to_string());
            task.task_runtime.pid = None;
            task.task_runtime.clear_attempt_start();
            task.task_runtime.current_phase = None;
            task.task_runtime.merge_result_pending = Some(false);
        }
    }
    registry.updated_at = Some(now.to_string());
}

mod branch_sync;
pub use branch_sync::sync_unmerged_branches;
pub(crate) use branch_sync::{recover_pending, sync_with_reader};

/// True when a branch follows one of the naming conventions MACC itself
/// creates.
///
/// These are used only to decide whether a *trailer-less* branch is worth
/// reporting; which tasks a branch actually carries is decided by its
/// `[macc:task <ID>]` commit trailers, never by its name.
///
/// The conventions, and where they come from:
/// * `ai/<tool>/<slot>`  -- `crate::create_worktrees`, the pool worktrees the
///   coordinator dispatches into. This is the one real runs produce, and it was
///   missing here: sync could not see the branches MACC had just made.
/// * `task/<task-id>`    -- the merge-gate salvage convention.
/// * `macc/worker-*`     -- legacy pool naming, kept for older projects.
fn branch_is_macc_managed(branch: &str) -> bool {
    if branch.starts_with("macc/worker-") || branch.starts_with("task/") {
        return true;
    }
    // ai/<tool>/<slot>: three segments, non-empty tool and slot.
    let mut parts = branch.split('/');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some("ai"), Some(tool), Some(slot), None) if !tool.is_empty() && !slot.is_empty()
    )
}

fn is_unmerged_branch_sync_state(state: &str) -> bool {
    let normalized = state.trim().to_ascii_lowercase();
    matches!(normalized.as_str(), "todo" | "error" | "failed")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::model::Task;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::SystemTime;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn make_task(id: &str, state: &str) -> Task {
        Task {
            id: id.to_string(),
            state: state.to_string(),
            title: Some(format!("Task {}", id)),
            ..Task::default()
        }
    }

    fn make_commit(sha: &str, message: &str) -> GitCommitInfo {
        let subject = message.lines().next().unwrap_or("").to_string();
        GitCommitInfo {
            parents: vec![],
            sha: sha.to_string(),
            subject,
            full_message: message.to_string(),
        }
    }

    fn make_registry(tasks: Vec<Task>) -> TaskRegistry {
        TaskRegistry {
            tasks,
            ..TaskRegistry::default()
        }
    }

    fn run_git(repo: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("run git command");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn git_stdout(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("run git command");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn create_commit(repo: &Path, file: &str, content: &str, message: &str) {
        let path = repo.join(file);
        fs::write(&path, content).expect("write file");
        run_git(repo, &["add", file]);
        run_git(repo, &["commit", "-m", message]);
    }

    fn make_test_repo() -> PathBuf {
        let suffix = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let repo = std::env::temp_dir().join(format!(
            "macc-sync-unmerged-tests-{}-{}-{}",
            std::process::id(),
            nanos,
            suffix
        ));
        fs::create_dir_all(&repo).expect("create temp repo");
        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "tests@example.com"]);
        run_git(&repo, &["config", "user.name", "MACC Tests"]);
        create_commit(&repo, "base.txt", "base\n", "chore: base");
        repo
    }

    #[test]
    fn reconcile_todo_task_from_tagged_commit() {
        let registry = make_registry(vec![
            make_task("WEB-001", "todo"),
            make_task("WEB-002", "in_progress"),
        ]);
        let commits = vec![make_commit(
            "abc123",
            "feat: WEB-001 - setup\n\n[macc:task WEB-001]",
        )];
        let report = reconcile(&registry, &commits);
        assert_eq!(report.reconciled.len(), 1);
        assert_eq!(report.reconciled[0].task_id, "WEB-001");
        assert_eq!(report.reconciled[0].previous_state, "todo");
        assert_eq!(report.reconciled[0].new_state, "merged");
    }

    #[test]
    fn reconcile_already_merged_task_skipped() {
        let registry = make_registry(vec![make_task("WEB-001", "merged")]);
        let commits = vec![make_commit(
            "abc123",
            "feat: WEB-001\n\n[macc:task WEB-001]",
        )];
        let report = reconcile(&registry, &commits);
        assert_eq!(report.reconciled.len(), 0);
        assert_eq!(report.already_done, vec!["WEB-001"]);
    }

    #[test]
    fn reconcile_legacy_commit_without_tags() {
        let registry = make_registry(vec![make_task("WEB-FRONTEND-006", "in_progress")]);
        let commits = vec![make_commit(
            "def456",
            "feat: WEB-FRONTEND-006 - Integrate Headless UI",
        )];
        let report = reconcile(&registry, &commits);
        assert_eq!(report.reconciled.len(), 1);
        assert_eq!(report.reconciled[0].task_id, "WEB-FRONTEND-006");
    }

    #[test]
    fn apply_report_persists_external_committed_ids_into_registry() {
        // sync-prd must persist cross-PRD task IDs into the registry so a
        // later dispatch (which only loads the registry, not the git log
        // again) recognises them as dependency satisfiers.
        let mut registry = make_registry(vec![make_task("CURRENT", "todo")]);
        assert!(registry.external_merged_task_ids.is_empty());
        let report = ReconcileReport {
            reconciled: vec![],
            already_done: vec![],
            external_committed_ids: vec!["PRIOR-LOT-001".into(), "PRIOR-LOT-002".into()],
            commits_scanned: 2,
            ..Default::default()
        };
        apply_reconcile_report(&mut registry, &report, "2026-05-22T13:00:00Z");
        assert!(registry.external_merged_task_ids.contains("PRIOR-LOT-001"));
        assert!(registry.external_merged_task_ids.contains("PRIOR-LOT-002"));
    }

    #[test]
    fn apply_report_accumulates_external_ids_across_runs() {
        // Each sync run extends the set rather than replacing it — older
        // lot deliveries remain recognised after a subsequent sync.
        let mut registry = make_registry(vec![make_task("CURRENT", "todo")]);
        registry
            .external_merged_task_ids
            .insert("OLDER-LOT-001".into());
        let report = ReconcileReport {
            reconciled: vec![],
            already_done: vec![],
            external_committed_ids: vec!["NEWER-LOT-001".into()],
            commits_scanned: 1,
            ..Default::default()
        };
        apply_reconcile_report(&mut registry, &report, "2026-05-22T13:01:00Z");
        assert!(registry.external_merged_task_ids.contains("OLDER-LOT-001"));
        assert!(registry.external_merged_task_ids.contains("NEWER-LOT-001"));
    }

    #[test]
    fn reconcile_unknown_task_id_recorded_as_external() {
        // Task IDs found in commit history that are not in the current
        // registry are now captured as `external_committed_ids` so the
        // dispatcher can recognise cross-lot dependencies as satisfied.
        let registry = make_registry(vec![make_task("WEB-001", "todo")]);
        let commits = vec![make_commit(
            "aaa111",
            "feat: UNKNOWN-999\n\n[macc:task UNKNOWN-999]",
        )];
        let report = reconcile(&registry, &commits);
        assert_eq!(report.reconciled.len(), 0);
        assert_eq!(report.already_done.len(), 0);
        assert_eq!(report.external_committed_ids, vec!["UNKNOWN-999"]);
    }

    #[test]
    fn reconcile_multiple_tasks_from_multiple_commits() {
        let registry = make_registry(vec![
            make_task("T-1", "todo"),
            make_task("T-2", "in_progress"),
            make_task("T-3", "merged"),
        ]);
        let commits = vec![
            make_commit("a1", "feat: T-1 - first\n\n[macc:task T-1]"),
            make_commit("a2", "feat: T-2 - second\n\n[macc:task T-2]"),
            make_commit("a3", "feat: T-3 - third\n\n[macc:task T-3]"),
        ];
        let report = reconcile(&registry, &commits);
        assert_eq!(report.reconciled.len(), 2);
        assert_eq!(report.already_done, vec!["T-3"]);
        assert_eq!(report.commits_scanned, 3);
    }

    #[test]
    fn apply_report_transitions_tasks() {
        let mut registry = make_registry(vec![
            make_task("T-1", "todo"),
            make_task("T-2", "in_progress"),
        ]);
        let report = ReconcileReport {
            reconciled: vec![ReconciledTask {
                task_id: "T-1".into(),
                previous_state: "todo".into(),
                new_state: "merged".into(),
                matched_commit_sha: "abc".into(),
                matched_commit_subject: "feat: T-1".into(),
            }],
            already_done: vec![],
            external_committed_ids: vec![],
            commits_scanned: 1,
            ..Default::default()
        };
        apply_reconcile_report(&mut registry, &report, "2026-03-17T12:00:00Z");
        assert_eq!(registry.tasks[0].state, "merged");
        assert_eq!(
            registry.tasks[0].task_runtime.extra["completion_commit_sha"],
            "abc"
        );
        assert_eq!(registry.tasks[1].state, "in_progress"); // untouched
    }

    #[test]
    fn reconciliation_restores_agent_verdict_but_never_human_approval() {
        use crate::coordinator::model::{GateKind, TaskGate};
        let mut agent = make_task("GATE", "todo");
        agent.gate = Some(TaskGate::default());
        let mut human = make_task("HUMAN", "todo");
        human.gate = Some(TaskGate {
            kind: GateKind::HumanApproval,
            ..Default::default()
        });
        let mut registry = make_registry(vec![agent, human]);
        let commits = vec![
            make_commit("merge", "chore: GATE - merge\n\n[macc:task GATE]"),
            make_commit(
                "proof",
                "chore: GATE - validation\n\n[macc:task GATE]\n[macc:gate_verdict rejected]",
            ),
            make_commit(
                "older",
                "chore: GATE - validation\n\n[macc:task GATE]\n[macc:gate_verdict accepted]",
            ),
            make_commit(
                "human",
                "chore: HUMAN - validation\n\n[macc:task HUMAN]\n[macc:gate_verdict accepted]",
            ),
        ];
        let report = reconcile(&registry, &commits);
        apply_reconcile_report(&mut registry, &report, "2026-10-03T00:00:00Z");
        assert!(registry.find_task("GATE").unwrap().is_merged());
        assert_eq!(
            registry
                .find_task("GATE")
                .unwrap()
                .task_runtime
                .gate_verdict,
            Some(GateVerdict::Rejected)
        );
        assert!(!registry
            .find_task("GATE")
            .unwrap()
            .gate_verdict_satisfies_dependencies());
        assert_eq!(registry.find_task("HUMAN").unwrap().state, "todo");
        assert_eq!(
            registry
                .find_task("HUMAN")
                .unwrap()
                .task_runtime
                .gate_verdict,
            None
        );
    }

    #[test]
    fn no_commits_produces_empty_report() {
        let registry = make_registry(vec![make_task("T-1", "todo")]);
        let report = reconcile(&registry, &[]);
        assert_eq!(report.reconciled.len(), 0);
        assert_eq!(report.commits_scanned, 0);
    }

    #[test]
    fn reconcile_merge_commit() {
        let registry = make_registry(vec![make_task("WEB-001", "queued")]);
        let commits = vec![make_commit(
            "m1",
            "macc: WEB-001 - merge task WEB-001\n\n[macc:task WEB-001]\n[macc:merge true]",
        )];
        let report = reconcile(&registry, &commits);
        assert_eq!(report.reconciled.len(), 1);
        assert_eq!(report.reconciled[0].task_id, "WEB-001");
    }

    #[test]
    fn sync_unmerged_branches_merges_orphaned_branch() {
        let repo = make_test_repo();
        run_git(&repo, &["checkout", "-b", "macc/worker-01"]);
        create_commit(
            &repo,
            "feature.txt",
            "feature\n",
            "feat: L4-SYNC-001\n\n[macc:task L4-SYNC-001]",
        );
        run_git(&repo, &["checkout", "main"]);

        let mut registry = make_registry(vec![make_task("L4-SYNC-001", "todo")]);
        let results = sync_unmerged_branches(&mut registry, &repo, "main").expect("sync branches");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, SyncBranchStatus::Merged);
        assert_eq!(results[0].merged_task_ids, vec!["L4-SYNC-001".to_string()]);
        assert_eq!(registry.tasks[0].state, "merged");
    }

    #[test]
    fn sync_preserves_tagged_work_from_a_retry_for_validation() {
        let repo = make_test_repo();
        run_git(&repo, &["checkout", "-b", "task/t-1"]);
        create_commit(&repo, "partial", "partial", "feat: T-1\n\n[macc:task T-1]");
        run_git(&repo, &["checkout", "main"]);
        let mut registry = make_registry(vec![make_task("T-1", "todo")]);
        registry.tasks[0].task_runtime.increment_retries();
        let results = sync_unmerged_branches(&mut registry, &repo, "main").unwrap();
        assert_eq!(results[0].status, SyncBranchStatus::SkippedTaskState);
        assert_eq!(registry.tasks[0].state, "todo");
        assert!(!repo.join("partial").exists());
    }

    /// The regression that stranded real work: `create_worktrees` names pool
    /// branches `ai/<tool>/<slot>`, but the old filter only knew `macc/worker-*`
    /// and "task id appears in the branch name". Neither matched, so `sync`
    /// silently ignored every branch the coordinator had just created.
    #[test]
    fn sync_recognises_the_ai_tool_slot_branches_macc_creates() {
        let repo = make_test_repo();
        run_git(
            &repo,
            &["checkout", "-b", "ai/codex/worker-01-20260813055116"],
        );
        create_commit(
            &repo,
            "feature.txt",
            "feature\n",
            "feat: L4H-ADDPERSON-001 - add relationships\n\n[macc:task L4H-ADDPERSON-001]",
        );
        run_git(&repo, &["checkout", "main"]);

        let mut registry = make_registry(vec![make_task("L4H-ADDPERSON-001", "todo")]);
        let results = sync_unmerged_branches(&mut registry, &repo, "main").expect("sync branches");

        let merged: Vec<_> = results
            .iter()
            .filter(|r| r.status == SyncBranchStatus::Merged)
            .collect();
        assert_eq!(merged.len(), 1, "got: {results:?}");
        assert_eq!(merged[0].branch, "ai/codex/worker-01-20260813055116");
        assert_eq!(registry.tasks[0].state, "merged");
    }

    /// The trailer decides, not the name. A branch whose name mentions no task
    /// and follows no MACC convention is still picked up when its commits carry
    /// `[macc:task <ID>]`.
    #[test]
    fn sync_follows_the_trailer_on_an_arbitrarily_named_branch() {
        let repo = make_test_repo();
        run_git(&repo, &["checkout", "-b", "some/renamed-branch"]);
        create_commit(
            &repo,
            "feature.txt",
            "feature\n",
            "feat: work\n\n[macc:task L4-SYNC-900]",
        );
        run_git(&repo, &["checkout", "main"]);

        let mut registry = make_registry(vec![make_task("L4-SYNC-900", "todo")]);
        let results = sync_unmerged_branches(&mut registry, &repo, "main").expect("sync branches");

        let merged: Vec<_> = results
            .iter()
            .filter(|r| r.status == SyncBranchStatus::Merged)
            .collect();
        assert_eq!(
            merged.len(),
            1,
            "the trailer must win over the name: {results:?}"
        );
        assert_eq!(registry.tasks[0].state, "merged");
    }

    /// Unrelated branches must stay out of the report entirely, or the useful
    /// rows drown in noise now that every local branch is scanned.
    #[test]
    fn sync_stays_quiet_about_unrelated_branches() {
        let repo = make_test_repo();
        run_git(&repo, &["checkout", "-b", "front/event"]);
        create_commit(&repo, "unrelated.txt", "x\n", "chore: unrelated work");
        run_git(&repo, &["checkout", "main"]);

        let mut registry = make_registry(vec![make_task("L4-SYNC-901", "todo")]);
        let results = sync_unmerged_branches(&mut registry, &repo, "main").expect("sync branches");
        assert!(
            results.is_empty(),
            "a branch with no MACC trailers and no MACC name must not be reported: {results:?}"
        );
    }

    /// A MACC-created branch whose commits lack trailers *is* worth reporting --
    /// it means something committed without tagging.
    #[test]
    fn sync_reports_a_macc_branch_missing_trailers() {
        let repo = make_test_repo();
        run_git(&repo, &["checkout", "-b", "ai/claude/worker-02"]);
        create_commit(&repo, "untagged.txt", "x\n", "chore: forgot the trailer");
        run_git(&repo, &["checkout", "main"]);

        let mut registry = make_registry(vec![make_task("L4-SYNC-902", "todo")]);
        let results = sync_unmerged_branches(&mut registry, &repo, "main").expect("sync branches");
        assert_eq!(results.len(), 1, "got: {results:?}");
        assert_eq!(results[0].status, SyncBranchStatus::SkippedNoTaskTags);
        assert_eq!(results[0].branch, "ai/claude/worker-02");
    }

    #[test]
    fn macc_managed_branch_naming_conventions() {
        for branch in [
            "ai/codex/worker-01-20260813055116",
            "ai/claude/worker-02",
            "task/l4h-addperson-001",
            "macc/worker-01",
        ] {
            assert!(
                super::branch_is_macc_managed(branch),
                "{branch} is a MACC convention"
            );
        }
        for branch in [
            "main",
            "front/event",
            "fix/lot4",
            "ai",
            "ai/codex",
            "ai//slot",
        ] {
            assert!(
                !super::branch_is_macc_managed(branch),
                "{branch} is not a MACC convention"
            );
        }
    }

    #[test]
    fn sync_unmerged_branches_leaves_the_operator_checkout_alone() {
        // `sync` used to check out the base branch in the repo root and merge
        // there, moving the operator's HEAD and requiring a clean tree.
        let repo = make_test_repo();
        run_git(&repo, &["checkout", "-b", "macc/worker-03"]);
        create_commit(
            &repo,
            "feature.txt",
            "feature\n",
            "feat: L4-SYNC-003\n\n[macc:task L4-SYNC-003]",
        );
        run_git(&repo, &["checkout", "main"]);
        run_git(&repo, &["checkout", "-b", "operator/wip"]);
        std::fs::write(repo.join("scratch.txt"), "uncommitted\n").expect("write wip");

        let mut registry = make_registry(vec![make_task("L4-SYNC-003", "todo")]);
        let results = sync_unmerged_branches(&mut registry, &repo, "main").expect("sync branches");

        assert_eq!(results[0].status, SyncBranchStatus::Merged);
        assert_eq!(
            git_stdout(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "operator/wip",
            "sync must not move the operator's HEAD"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("scratch.txt")).expect("read"),
            "uncommitted\n",
            "sync must not disturb uncommitted work"
        );
        // The base branch advanced even though it was never checked out.
        assert!(!git_stdout(&repo, &["log", "--oneline", "main", "--", "feature.txt"]).is_empty());
    }

    #[test]
    fn sync_unmerged_branches_conflict_is_skipped() {
        let repo = make_test_repo();
        run_git(&repo, &["checkout", "-b", "macc/worker-02"]);
        create_commit(
            &repo,
            "conflict.txt",
            "branch change\n",
            "feat: L4-SYNC-002\n\n[macc:task L4-SYNC-002]",
        );
        run_git(&repo, &["checkout", "main"]);
        create_commit(
            &repo,
            "conflict.txt",
            "main change\n",
            "chore: conflicting main update",
        );

        let mut registry = make_registry(vec![make_task("L4-SYNC-002", "todo")]);
        let results = sync_unmerged_branches(&mut registry, &repo, "main").expect("sync branches");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, SyncBranchStatus::MergeFailed);
        assert_eq!(registry.tasks[0].state, "todo");
    }

    #[test]
    fn sync_unmerged_branches_returns_empty_when_no_candidates() {
        let repo = make_test_repo();
        let mut registry = make_registry(vec![make_task("L4-SYNC-003", "todo")]);
        let results = sync_unmerged_branches(&mut registry, &repo, "main").expect("sync branches");
        assert!(results.is_empty());
        assert_eq!(registry.tasks[0].state, "todo");
    }
}

#[cfg(test)]
#[path = "commit_reconciler_completion_tests.rs"]
mod completion_tests;
