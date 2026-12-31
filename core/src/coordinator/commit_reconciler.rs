//! Deterministic reconciliation of task state from git commit history.
//!
//! Scans commits on the reference branch for MACC task ID tags (see
//! [`crate::commit_message`]) and transitions matching tasks that are still
//! `todo`, `claimed`, `in_progress`, `pr_open`, `changes_requested`, or
//! `queued` to `merged`.
//!
//! This module is pure business logic — no CLI, no UI.

use crate::commit_message;
use crate::coordinator::integration::IntegrationWorktree;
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

/// A single commit parsed from `git log`.
#[derive(Debug, Clone)]
pub struct GitCommitInfo {
    pub sha: String,
    pub subject: String,
    pub full_message: String,
}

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

/// Read commits in `base..head` (or all commits on `head` if base is None).
///
/// Uses `git log --format` with a NUL-delimited format to handle multi-line
/// commit messages reliably.
pub fn read_commit_range(
    repo_root: &Path,
    base: Option<&str>,
    head: &str,
) -> Result<Vec<GitCommitInfo>> {
    // Format: <sha>\x1f<subject>\x1f<body>\x00
    // \x1f = unit separator, \x00 = record separator
    let range = match base {
        Some(b) => format!("{}..{}", b, head),
        None => head.to_string(),
    };
    let output = git::run_git_output_mapped(
        repo_root,
        &["log", "--format=%H%x1f%s%x1f%b%x00", &range],
        "read git log for commit reconciliation",
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // If the range is invalid (e.g. base doesn't exist), return empty.
        if stderr.contains("unknown revision") || stderr.contains("bad revision") {
            return Ok(Vec::new());
        }
        return Err(MaccError::Validation(format!("git log failed: {}", stderr)));
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let mut commits = Vec::new();
    for record in raw.split('\0') {
        let record = record.trim();
        if record.is_empty() {
            continue;
        }
        let parts: Vec<&str> = record.splitn(3, '\x1f').collect();
        if parts.len() < 2 {
            continue;
        }
        let sha = parts[0].trim().to_string();
        let subject = parts[1].trim().to_string();
        let body = if parts.len() == 3 {
            parts[2].trim().to_string()
        } else {
            String::new()
        };
        let full_message = if body.is_empty() {
            subject.clone()
        } else {
            format!("{}\n\n{}", subject, body)
        };
        commits.push(GitCommitInfo {
            sha,
            subject,
            full_message,
        });
    }
    Ok(commits)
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
/// and returns the resulting set. Empty when the ref is unknown.
///
/// Use this to recognise dependencies on tasks delivered in earlier PRD lots:
/// such tasks are not in the current registry's `tasks` array, but their
/// commits live on the reference branch and should satisfy dependency edges.
pub fn discover_committed_task_ids(repo_root: &Path, head_ref: &str) -> Result<HashSet<String>> {
    let commits = read_commit_range(repo_root, None, head_ref)?;
    let mut ids = HashSet::new();
    for commit in &commits {
        if let Some(task_id) = crate::commit_completion::task_id(&commit.full_message) {
            ids.insert(task_id);
        }
    }
    Ok(ids)
}

/// Extract all task IDs found in a list of commits.
///
/// Returns a map of task_id -> (first matching commit sha, subject).
fn extract_task_ids_from_commits(commits: &[GitCommitInfo]) -> BTreeMap<String, (String, String)> {
    let mut found: BTreeMap<String, (String, String)> = BTreeMap::new();
    for commit in commits {
        if let Some(task_id) = crate::commit_completion::task_id(&commit.full_message) {
            found
                .entry(task_id)
                .or_insert_with(|| (commit.sha.clone(), commit.subject.clone()));
        }
    }
    found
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
    let tasks: BTreeMap<_, _> = registry.tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    let commit_tasks = extract_task_ids_from_commits(commits);
    let mut report = ReconcileReport {
        commits_scanned: commits.len(),
        ..Default::default()
    };

    for commit in commits {
        let parsed = commit_message::parse(&commit.full_message);
        if let (Some(id), Some(verdict)) = (
            crate::commit_completion::task_id(&commit.full_message),
            parsed.tags.get("gate_verdict"),
        ) {
            if let Ok(verdict) = verdict.parse::<GateVerdict>() {
                report.completion_verdicts.entry(id).or_insert(verdict);
            }
        }
    }

    for (task_id, (sha, subject)) in &commit_tasks {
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
                matched_commit_sha: sha.clone(),
                matched_commit_subject: subject.clone(),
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
    Ok(reconcile(&current, commits))
}

/// Apply the reconciliation report to a mutable task registry.
///
/// Transitions reconciled tasks to `merged` and clears their assignment.
/// Also persists `external_committed_ids` into
/// `registry.external_merged_task_ids` so the dispatcher can satisfy
/// cross-PRD dependency edges on later cycles without re-scanning git.
pub fn apply_reconcile_report(registry: &mut TaskRegistry, report: &ReconcileReport, now: &str) {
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
    registry.recompute_resource_locks(now);
    registry.updated_at = Some(now.to_string());
}

fn list_local_branches(repo_root: &Path) -> Result<Vec<String>> {
    let output = git::run_git_output_mapped(
        repo_root,
        &["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads"],
        "list local git branches",
    )?;
    if !output.status.success() {
        return Err(MaccError::Validation(format!(
            "failed to list branches: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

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
    normalized == "todo"
        || normalized == "error"
        || normalized == "failed"
        || normalized.contains("error")
}

fn merge_branch_into_base(merge_dir: &Path, candidate: &str) -> Result<std::process::Output> {
    git::run_git_output_mapped(
        merge_dir,
        &["merge", "--no-ff", "--no-edit", candidate],
        "merge branch during sync reconciliation",
    )
}

pub fn sync_unmerged_branches(
    registry: &mut TaskRegistry,
    repo_root: &Path,
    base_branch: &str,
) -> Result<Vec<SyncBranchResult>> {
    // Every local branch is a candidate. The `[macc:task <ID>]` trailers on its
    // commits decide whether it carries task work -- a branch-name filter here
    // would (and did) hide branches MACC itself created, because the pattern
    // list never matched the `ai/<tool>/<slot>` names `create_worktrees`
    // produces. Names are used further down only to decide whether a
    // trailer-less branch is worth reporting.
    //
    // Cost is one `git log <base>..<branch>` per local branch, which is fine
    // for an explicit `macc coordinator sync`.
    let mut branches: Vec<String> = list_local_branches(repo_root)?
        .into_iter()
        .filter(|branch| branch != base_branch)
        .collect();
    branches.sort();
    branches.dedup();

    // Integrate in the coordinator's private worktree rather than checking the
    // base branch out here: `macc coordinator sync` must not move the
    // operator's HEAD or merge into their working tree.
    let integration = IntegrationWorktree::acquire(repo_root, base_branch)?;
    let merge_dir = integration.path().to_path_buf();

    let mut out = Vec::new();
    for branch in &branches {
        let candidate =
            git::resolve_ref(repo_root, &format!("refs/heads/{branch}")).ok_or_else(|| {
                MaccError::Validation(format!("Branch {branch} disappeared during sync"))
            })?;
        let commits = read_commit_range(repo_root, Some(integration.base_sha()), &candidate)?;
        let task_commits = extract_task_ids_from_commits(&commits);
        let discovered_task_ids: Vec<String> = task_commits.keys().cloned().collect();
        let unfinished = crate::commit_completion::unfinished_task_ids(
            commits.iter().map(|commit| commit.full_message.as_str()),
        );
        if !unfinished.is_empty() {
            out.push(SyncBranchResult {
                branch: branch.clone(),
                discovered_task_ids,
                merged_task_ids: Vec::new(),
                status: SyncBranchStatus::SkippedTaskState,
                detail: Some(format!(
                    "unfinished task commits without a later delivery: {}",
                    unfinished.join(", ")
                )),
            });
            continue;
        }

        if discovered_task_ids.is_empty() {
            // Report only branches MACC created: a MACC-managed branch with no
            // trailers is a real signal (something committed without tagging).
            // An unrelated branch is simply not ours, and reporting every one
            // would bury the useful rows in noise.
            if branch_is_macc_managed(branch) {
                out.push(SyncBranchResult {
                    branch: branch.clone(),
                    discovered_task_ids,
                    merged_task_ids: Vec::new(),
                    status: SyncBranchStatus::SkippedNoTaskTags,
                    detail: Some("no [macc:task TASK-ID] tags found in branch commits".to_string()),
                });
            }
            continue;
        }

        // A retained checkout belongs to the phase pipeline. Even an unrelated
        // eligible trailer in its history must not publish its unreviewed tip.
        let retained = registry.tasks.iter().find(|task| {
            !is_terminal_state(&task.state)
                && (task.branch() == Some(branch.as_str())
                    || task.task_runtime.last_branch.as_deref() == Some(branch.as_str())
                    || (discovered_task_ids.contains(&task.id)
                        && (requires_phase_validation(task)
                            || task.task_runtime.retries_count() > 0
                            || task.task_runtime.attempt.unwrap_or_default() > 0)))
        });
        if let Some(task) = retained {
            out.push(SyncBranchResult {
                branch: branch.clone(),
                discovered_task_ids,
                merged_task_ids: Vec::new(),
                status: SyncBranchStatus::SkippedTaskState,
                detail: Some(format!(
                    "Task {} requires retained phase validation",
                    task.id
                )),
            });
            continue;
        }

        // A merge publishes every task in the branch. Never authorize a
        // subset and then publish its blocked siblings along with it.
        let check = || -> Result<()> {
            for id in &discovered_task_ids {
                let Some(task) = registry.find_task(id) else {
                    return Err(MaccError::Validation(format!("Unknown delivery task {id}")));
                };
                if !is_unmerged_branch_sync_state(&task.state)
                    || task.task_runtime.reviews_used() > 0
                {
                    return Err(MaccError::Validation(format!(
                        "Task {id} requires phase validation or is not eligible (state={})",
                        task.state
                    )));
                }
            }
            super::delivery_evidence::check_publication(
                repo_root,
                registry,
                integration.base_sha(),
                discovered_task_ids.iter().map(String::as_str),
                false,
            )
        };
        let skipped = |error: MaccError| SyncBranchResult {
            branch: branch.clone(),
            discovered_task_ids: discovered_task_ids.clone(),
            merged_task_ids: Vec::new(),
            status: SyncBranchStatus::SkippedTaskState,
            detail: Some(error.to_string()),
        };
        if let Err(error) = check() {
            out.push(skipped(error));
            continue;
        }

        let merge_output = merge_branch_into_base(&merge_dir, &candidate)?;
        let failure = if merge_output.status.success() {
            let _decision_fence = super::delivery_evidence::publication_lock(repo_root)?;
            if let Err(error) = check() {
                out.push(skipped(error));
                integration.reset()?;
                continue;
            }
            match integration.publish(branch) {
                Ok(outcome) => outcome.failure_detail(),
                Err(error) => Some(error.to_string()),
            }
        } else {
            Some(
                String::from_utf8_lossy(&merge_output.stderr)
                    .trim()
                    .to_owned(),
            )
        };
        if let Some(detail) = failure {
            out.push(SyncBranchResult {
                branch: branch.clone(),
                discovered_task_ids,
                merged_task_ids: Vec::new(),
                status: SyncBranchStatus::MergeFailed,
                detail: Some(detail),
            });
        } else {
            let report = ReconcileReport {
                reconciled: discovered_task_ids
                    .iter()
                    .filter_map(|task_id| {
                        let (sha, subject) = task_commits.get(task_id)?;
                        let previous_state = registry
                            .tasks
                            .iter()
                            .find(|task| task.id == *task_id)?
                            .state
                            .clone();
                        Some(ReconciledTask {
                            task_id: task_id.clone(),
                            previous_state,
                            new_state: WorkflowState::Merged.as_str().to_string(),
                            matched_commit_sha: sha.clone(),
                            matched_commit_subject: subject.clone(),
                        })
                    })
                    .collect(),
                already_done: Vec::new(),
                external_committed_ids: Vec::new(),
                commits_scanned: commits.len(),
                completion_verdicts: reconcile(registry, &commits).completion_verdicts,
            };
            let now = crate::coordinator::helpers::now_iso_coordinator();
            apply_reconcile_report(registry, &report, &now);
            out.push(SyncBranchResult {
                branch: branch.clone(),
                merged_task_ids: discovered_task_ids.clone(),
                discovered_task_ids,
                status: SyncBranchStatus::Merged,
                detail: None,
            });
        }
        // Reset between candidates so a failed merge cannot leak into the next.
        integration.reset()?;
    }

    Ok(out)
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
