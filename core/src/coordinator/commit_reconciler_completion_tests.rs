//! Git-backed regressions for checkpoint exclusion during startup and branch sync.
use super::*;
use serde_json::json;

fn git(root: &Path, args: &[&str]) -> String {
    let output =
        crate::git::run_git_output_mapped(root, args, "completion regression fixture").unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().into()
}
fn registry() -> TaskRegistry {
    TaskRegistry::from_value(
        &json!({"tasks":[{"id":"TASK-001","state":"todo"},{"id":"TASK-002","state":"failed"}]}),
    )
    .unwrap()
}
fn repo() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "user.email", "test@example.invalid"]);
    commit(root, "base.txt", "base", "Initialize repository");
    temp
}
fn commit(root: &Path, file: &str, body: &str, message: &str) {
    std::fs::write(root.join(file), body).unwrap();
    git(root, &["add", file]);
    git(root, &["commit", "-qm", message]);
}
#[test]
fn checkpoint_ids_and_gate_tags_do_not_complete_local_or_external_tasks() {
    for message in [
        "wip: TASK-001 implementation",
        "wip: TASK-001 implementation\n\n[macc:task TASK-001]\n[macc:gate_verdict accepted]",
        "feat: TASK-001 partial\n\n[macc:task TASK-001]\n[macc:result precondition_unmet]",
    ] {
        let commits = vec![GitCommitInfo {
            parents: vec![],
            sha: "checkpoint".into(),
            subject: message.lines().next().unwrap().into(),
            full_message: message.into(),
        }];
        let report = reconcile(&registry(), &commits);
        assert!(report.reconciled.is_empty(), "{message}");
        assert!(report.completion_verdicts.is_empty());
        assert!(reconcile(&TaskRegistry::default(), &commits)
            .external_committed_ids
            .is_empty());
    }
}
#[test]
fn wip_only_branch_is_not_merged_and_published_wip_does_not_satisfy_dependencies() {
    let temp = repo();
    let root = temp.path();
    let base = git(root, &["rev-parse", "main"]);
    git(root, &["checkout", "-qb", "ai/test-tool/worker-01"]);
    commit(
        root,
        "partial.txt",
        "unfinished",
        "wip: TASK-001 implementation",
    );
    let mut tasks = registry();
    let results = sync_unmerged_branches(&mut tasks, root, "main").unwrap();
    assert_eq!(tasks.tasks[0].state, "todo");
    assert!(results.iter().all(|r| r.status != SyncBranchStatus::Merged));
    assert_eq!(git(root, &["rev-parse", "main"]), base);
    assert_eq!(git(root, &["show", "HEAD:partial.txt"]), "unfinished");
    // Even when an operator publishes the checkpoint, clearing transient state
    // must not turn it into delivery or an external dependency completion.
    git(root, &["checkout", "main"]);
    git(root, &["merge", "--ff-only", "ai/test-tool/worker-01"]);
    assert!(!discover_committed_task_ids(root, "main")
        .unwrap()
        .contains("TASK-001"));
    let commits = read_commit_range(root, None, "main").unwrap();
    assert!(reconcile(&tasks, &commits).reconciled.is_empty());
}
#[test]
fn mixed_branch_waits_until_its_partial_task_has_a_later_delivery() {
    let temp = repo();
    let root = temp.path();
    let base = git(root, &["rev-parse", "main"]);
    git(root, &["checkout", "-qb", "ai/test-tool/worker-01"]);
    commit(
        root,
        "complete.txt",
        "done",
        "feat: TASK-001 - delivered\n\n[macc:task TASK-001]",
    );
    commit(
        root,
        "partial.txt",
        "unfinished",
        "wip: TASK-002\n\n[macc:task TASK-002]",
    );
    let mut tasks = registry();
    let skipped = sync_unmerged_branches(&mut tasks, root, "main").unwrap();
    assert!(skipped.iter().all(|r| r.status != SyncBranchStatus::Merged));
    assert_eq!(git(root, &["rev-parse", "main"]), base);
    assert_eq!(tasks.tasks[0].state, "todo");
    assert_eq!(tasks.tasks[1].state, "failed");
    commit(
        root,
        "partial.txt",
        "finished",
        "feat: TASK-002 - delivered\n\n[macc:task TASK-002]",
    );
    let completed = sync_unmerged_branches(&mut tasks, root, "main").unwrap();
    assert!(completed
        .iter()
        .any(|r| r.status == SyncBranchStatus::Merged));
    assert!(tasks.tasks.iter().all(|task| task.state == "merged"));
    let ids = discover_committed_task_ids(root, "main").unwrap();
    assert!(ids.contains("TASK-001"));
    assert!(ids.contains("TASK-002"));
}
#[test]
fn a_new_checkpoint_after_a_delivery_does_not_get_merged_implicitly() {
    let temp = repo();
    let root = temp.path();
    let base = git(root, &["rev-parse", "main"]);
    git(root, &["checkout", "-qb", "ai/test-tool/worker-01"]);
    commit(
        root,
        "source.txt",
        "delivered",
        "feat: TASK-001 - delivered",
    );
    commit(
        root,
        "source.txt",
        "new unfinished work",
        "checkpoint: TASK-001",
    );
    let mut tasks = registry();
    sync_unmerged_branches(&mut tasks, root, "main").unwrap();
    assert_eq!(git(root, &["rev-parse", "main"]), base);
    assert_eq!(tasks.tasks[0].state, "todo");
}

#[test]
fn an_integrated_dev_commit_cannot_complete_a_released_task_under_review() {
    let mut tasks = registry();
    tasks.tasks[0]
        .task_runtime
        .extra
        .insert("decision_context".into(), json!({"phase":"dev"}));
    let msg = "feat: TASK-001 - implemented\n\n[macc:task TASK-001]\n[macc:phase dev]";
    let commit = GitCommitInfo {
        parents: vec![],
        sha: "test".into(),
        subject: "implemented".into(),
        full_message: msg.into(),
    };
    assert!(reconcile(&tasks, &[commit]).reconciled.is_empty());
}

fn gated_registry() -> TaskRegistry {
    TaskRegistry::from_value(&json!({"tasks":[
        {"id":"TASK-001","state":"merged"},
        {"id":"APPROVAL","state":"approved","dependencies":["TASK-001"],
         "gate":{"kind":"human_approval","subject_task":"TASK-001",
            "required_approvers":[{"role":"OWNER"}],"quorum":"all","expires_after_days":1}},
        {"id":"TASK-002","state":"todo","dependencies":["APPROVAL"]}
    ]}))
    .unwrap()
}

fn branch_with_dependent(root: &Path) -> String {
    commit(
        root,
        "subject",
        "v1",
        "feat: TASK-001 - subject\n\n[macc:task TASK-001]",
    );
    let revision = git(root, &["rev-parse", "HEAD"]);
    git(root, &["switch", "-qc", "release"]);
    commit(
        root,
        "dependent",
        "changes",
        "feat: TASK-002 - dependent\n\n[macc:task TASK-002]",
    );
    git(root, &["switch", "-q", "main"]);
    revision
}

#[test]
fn sync_requires_live_approval_for_the_revision_on_the_reference() {
    use crate::coordinator::model::{ApprovalDecision, ApprovalRecord};
    use crate::coordinator_storage::{CoordinatorStoragePaths, SqliteStorage};
    for (state, vote, changed) in [
        ("waiting_approval", None, false),
        ("rejected", Some(ApprovalDecision::Rejected), false),
        ("expired", Some(ApprovalDecision::Approved), false),
        ("waiting_approval", Some(ApprovalDecision::Approved), true),
        ("approved", Some(ApprovalDecision::Approved), false),
    ] {
        let temp = repo();
        let root = temp.path();
        let revision = branch_with_dependent(root);
        let mut tasks = gated_registry();
        if let Some(decision) = vote {
            let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(
                &crate::ProjectPaths::from_root(root),
            ));
            storage
                .append_gate_decision(
                    "APPROVAL",
                    &ApprovalRecord {
                        decision,
                        role: "OWNER".into(),
                        actor: "owner".into(),
                        revision: Some(revision),
                        evidence: None,
                        reason: None,
                        recorded_at: if state == "expired" {
                            "2000-01-01T00:00:00Z".into()
                        } else {
                            chrono::Utc::now().to_rfc3339()
                        },
                    },
                )
                .unwrap();
        }
        if changed {
            commit(
                root,
                "subject",
                "v2",
                "fix: TASK-001 - revised\n\n[macc:task TASK-001]",
            );
        }
        let base = git(root, &["rev-parse", "main"]);
        // Simulate an obsolete approval cached by a previous coordinator cycle.
        let results = sync_unmerged_branches(&mut tasks, root, "main").unwrap();
        let result = &results[0];
        let delivered = state == "approved";
        assert_eq!(
            result.status == SyncBranchStatus::Merged,
            delivered,
            "{state}: {result:?}"
        );
        assert_eq!(tasks.find_task("TASK-002").unwrap().is_merged(), delivered);
        assert_eq!(git(root, &["rev-parse", "main"]) != base, delivered);
        assert_eq!(root.join("dependent").exists(), delivered);
        if !delivered {
            let reason = result.detail.as_deref().unwrap();
            assert!(
                reason.contains("APPROVAL") && reason.contains(state),
                "{reason}"
            );
        }
    }
}

#[test]
fn sync_checks_every_task_against_prior_deliveries_including_agent_verdicts() {
    let temp = repo();
    let root = temp.path();
    branch_with_dependent(root);
    git(root, &["switch", "-q", "release"]);
    commit(root, "other", "ready", "feat: TASK-003 - ready");
    git(root, &["switch", "-q", "main"]);
    let mut tasks = TaskRegistry::from_value(&json!({"tasks":[
        {"id":"TASK-001","state":"todo"},
        {"id":"TASK-002","state":"todo","dependencies":["TASK-001"]},
        {"id":"TASK-003","state":"todo"}
    ]}))
    .unwrap();
    tasks
        .external_merged_task_ids
        .insert("TASK-001".to_string());
    let base = git(root, &["rev-parse", "main"]);
    for verdict in [
        None,
        Some(GateVerdict::Rejected),
        Some(GateVerdict::Accepted),
    ] {
        if let Some(verdict) = verdict {
            let subject = &mut tasks.tasks[0];
            subject.state = "merged".into();
            subject.gate =
                Some(serde_json::from_value(json!({"required_verdict":"accepted"})).unwrap());
            subject.task_runtime.gate_verdict = Some(verdict);
        }
        let results = sync_unmerged_branches(&mut tasks, root, "main").unwrap();
        let delivered = verdict == Some(GateVerdict::Accepted);
        assert_eq!(
            results[0].status == SyncBranchStatus::Merged,
            delivered,
            "{results:?}"
        );
        assert_eq!(git(root, &["rev-parse", "main"]) != base, delivered);
        assert_eq!(tasks.tasks[1].is_merged(), delivered);
        assert_eq!(tasks.tasks[2].is_merged(), delivered);
    }
}

#[test]
fn sync_cannot_substitute_a_trailer_for_a_decision_receipt() {
    let temp = repo();
    let root = temp.path();
    let base = branch_with_dependent(root);
    std::fs::create_dir_all(root.join(".macc")).unwrap();
    std::fs::write(
        root.join(".macc/macc.yaml"),
        "tools:\n  enabled: [test-tool]\nautomation:\n  coordinator:\n    decisions:\n      enabled: true\n",
    )
    .unwrap();
    assert!(crate::coordinator::decisions::policy(root).unwrap().enabled);
    let mut tasks = registry();
    let results = sync_unmerged_branches(&mut tasks, root, "main").unwrap();
    assert_eq!(results[0].status, SyncBranchStatus::SkippedTaskState);
    assert_eq!(git(root, &["rev-parse", "main"]), base);
    assert!(!tasks.tasks[1].is_merged());
}

#[test]
fn historical_commits_do_not_bypass_the_ledger_or_unmet_dependencies() {
    let temp = repo();
    let root = temp.path();
    branch_with_dependent(root);
    git(root, &["merge", "--ff-only", "release"]);
    let commits = read_commit_range(root, None, "main").unwrap();
    let tasks = gated_registry();
    assert!(reconcile_reference(root, &tasks, &commits)
        .unwrap()
        .reconciled
        .is_empty());

    let mut tasks = registry();
    tasks.tasks[1].state = "todo".into();
    tasks.tasks[1].dependencies = vec!["TASK-001".into()];
    assert!(reconcile(&tasks, &commits[..1]).reconciled.is_empty());
    assert_eq!(reconcile(&tasks, &commits).reconciled.len(), 2);
}

#[test]
fn an_upstream_veto_invalidates_cached_approvals_in_reverse_prd_order() {
    let registry = TaskRegistry::from_value(&json!({"tasks":[
        {"id":"TASK-002","state":"todo","dependencies":["FINAL"]},
        {"id":"FINAL","state":"approved","dependencies":["SECOND"],
         "gate":{"kind":"human_approval","subject_task":"TASK-001"}},
        {"id":"SECOND","state":"approved","dependencies":["FIRST"],
         "gate":{"kind":"human_approval","subject_task":"TASK-001"}},
        {"id":"FIRST","state":"rejected","dependencies":["TASK-001"],
         "gate":{"kind":"human_approval","subject_task":"TASK-001"}},
        {"id":"TASK-001","state":"merged"}
    ]}))
    .unwrap();
    let satisfied =
        crate::coordinator::task_selector::effective_dependency_ids(&registry, std::iter::empty());
    assert_eq!(satisfied, HashSet::from(["TASK-001".to_owned()]));
}

#[test]
fn sync_refuses_the_whole_diff_when_any_commit_lacks_authorization() {
    for (message, blocked, first) in [
        ("unrelated experiment", false, false),
        ("unrelated experiment", false, true),
        ("feat: TASK-001 - blocked", true, true),
        ("feat: UNKNOWN-999 - outside this PRD", false, false),
        (
            "feat: TASK-001 - conflicting subject\n\n[macc:task TASK-002]",
            true,
            false,
        ),
        (
            "fix: changes\n\n[macc:task TASK-001]\n[macc:task TASK-002]",
            true,
            false,
        ),
    ] {
        let temp = repo();
        let root = temp.path();
        let base = git(root, &["rev-parse", "HEAD"]);
        git(root, &["switch", "-qc", "release"]);
        let delivery = ("delivery.txt", "feat: TASK-002 - complete");
        let other = ("extra.txt", message);
        for (path, subject) in if first {
            [other, delivery]
        } else {
            [delivery, other]
        } {
            commit(root, path, "data", subject);
        }
        let head = git(root, &["rev-parse", "HEAD"]);
        git(root, &["switch", "-q", "main"]);
        let mut tasks = registry();
        if blocked {
            tasks.tasks[0].state = "blocked".into();
        }
        let before = tasks.clone();
        let results = sync_unmerged_branches(&mut tasks, root, "main").unwrap();
        assert_eq!(
            results[0].status,
            SyncBranchStatus::SkippedTaskState,
            "{message}"
        );
        let detail = results[0].detail.as_deref().unwrap();
        assert!(
            detail.contains("delivery.txt")
                && detail.contains("extra.txt")
                && detail.contains(&format!("git diff {base}...{head} --")),
            "{detail}"
        );
        assert_eq!(tasks, before);
        assert_eq!(git(root, &["rev-parse", "main"]), base);
        assert_eq!(git(root, &["rev-parse", "release"]), head);
        assert!(!root.join("delivery.txt").exists());
    }
}

#[cfg(unix)]
fn install_hook(root: &Path, event: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let hook = root.join(".git/hooks").join(event);
    std::fs::write(&hook, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    std::fs::set_permissions(hook, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn moving_the_source_before_or_during_private_merge_cancels_publication() {
    for event in ["post-checkout", "post-merge"] {
        let temp = repo();
        let root = temp.path();
        let base = branch_with_dependent(root);
        git(root, &["switch", "-q", "release"]);
        commit(root, "added-late", "unapproved", "experiment");
        let moved = git(root, &["rev-parse", "HEAD"]);
        git(root, &["switch", "-q", "main"]);
        git(root, &["branch", "-f", "release", "release~"]);
        install_hook(
            root,
            event,
            &format!("git update-ref refs/heads/release {moved}"),
        );
        let mut tasks = registry();
        let results = sync_unmerged_branches(&mut tasks, root, "main").unwrap();
        assert_eq!(git(root, &["rev-parse", "release"]), moved);
        assert_eq!(git(root, &["rev-parse", "main"]), base);
        assert!(!tasks.tasks[1].is_merged());
        let reason = results[0].detail.as_deref().unwrap();
        assert!(
            reason.contains("moved") && reason.contains("added-late"),
            "{event}: {reason}"
        );
    }
}

#[cfg(unix)]
#[test]
fn changing_the_private_merge_tree_with_identical_parents_cancels_publication() {
    let temp = repo();
    let root = temp.path();
    let base = branch_with_dependent(root);
    install_hook(
        root,
        "post-merge",
        "echo unapproved > dependent\ngit add dependent\n\
         git update-ref HEAD $(echo altered | git commit-tree $(git write-tree) -p HEAD^1 -p HEAD^2)",
    );
    let mut tasks = registry();
    let results = sync_unmerged_branches(&mut tasks, root, "main").unwrap();
    assert!(results[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("authorized tree"));
    assert_eq!(git(root, &["rev-parse", "main"]), base);
    assert!(!tasks.tasks[1].is_merged());
}

#[test]
fn each_authorized_branch_uses_the_previous_published_tree_as_its_base() {
    let temp = repo();
    let root = temp.path();
    branch_with_dependent(root);
    git(root, &["switch", "-qc", "second"]);
    commit(
        root,
        "binary",
        "data\0with\0nul",
        "feat: TASK-001 - add binary",
    );
    git(root, &["switch", "-q", "main"]);
    let mut tasks = registry();
    let results = sync_unmerged_branches(&mut tasks, root, "main").unwrap();
    assert_eq!(results.len(), 2);
    assert!(
        results.iter().all(|r| r.status == SyncBranchStatus::Merged),
        "{results:?}"
    );
    assert!(tasks.tasks.iter().all(|t| t.is_merged()));
    assert_eq!(
        std::fs::read(root.join("binary")).unwrap(),
        b"data\0with\0nul"
    );
    assert_eq!(std::fs::read(root.join("dependent")).unwrap(), b"changes");
}

#[cfg(unix)]
#[path = "commit_reconciler_concurrent_tests.rs"]
mod concurrent;

fn reference_report(root: &Path, tasks: &TaskRegistry) -> Result<ReconcileReport> {
    let commits = read_commit_range(root, None, "main")?;
    reconcile_reference(root, tasks, &commits)
}

#[test]
fn revert_withdraws_older_proofs_and_a_reapply_restores_the_original_revision() {
    let temp = repo();
    let root = temp.path();
    let mut tasks = registry();
    let message = "feat: TASK-001 - change\n\n[macc:task TASK-001]";
    commit(root, "first", "old", message);
    commit(root, "second", "new", message);
    let revision = git(root, &["rev-parse", "HEAD"]);
    let report = reference_report(root, &tasks).unwrap();
    apply_reconcile_report(&mut tasks, &report, "before");
    assert!(tasks.tasks[0].is_merged());

    git(root, &["revert", "--no-edit", "HEAD"]);
    assert!(!root.join("second").exists());
    let report = reference_report(root, &tasks).unwrap();
    assert!(report.reconciled.is_empty());
    assert_eq!(
        report.invalidated["TASK-001"],
        git(root, &["rev-parse", "HEAD"])
    );
    apply_reconcile_report(&mut tasks, &report, "after");
    assert_eq!(tasks.tasks[0].state, "todo");
    assert!(!tasks.tasks[0]
        .task_runtime
        .extra
        .contains_key("completion_commit_sha"));
    assert_eq!(
        crate::git::latest_commit_with_task_trailer(root, "main", "TASK-001").unwrap(),
        None
    );

    git(root, &["revert", "--no-edit", "HEAD"]);
    let report = reference_report(root, &tasks).unwrap();
    assert!(report.invalidated.is_empty());
    assert_eq!(report.reconciled[0].matched_commit_sha, revision);
    assert_eq!(
        crate::git::latest_commit_with_task_trailer(root, "main", "TASK-001").unwrap(),
        Some(revision)
    );
}

#[test]
fn a_new_delivery_after_revert_does_not_inherit_the_cancelled_verdict() {
    let temp = repo();
    let root = temp.path();
    commit(
        root,
        "proof",
        "old",
        "feat: TASK-001 - old\n\n[macc:task TASK-001]\n[macc:gate_verdict accepted]",
    );
    let mut tasks = registry();
    let original = reference_report(root, &tasks).unwrap();
    apply_reconcile_report(&mut tasks, &original, "before");
    assert!(tasks.tasks[0].task_runtime.gate_verdict.is_some());
    git(root, &["revert", "--no-edit", "HEAD"]);
    let report = reference_report(root, &registry()).unwrap();
    assert!(report.completion_verdicts.is_empty());
    assert!(report.reconciled.is_empty());
    commit(
        root,
        "proof",
        "fixed",
        "feat: TASK-001 - replacement\n\n[macc:task TASK-001]",
    );
    let mut live = tasks.clone();
    refresh_dependency_evidence(root, "main", &mut live).unwrap();
    assert!(live.tasks[0].task_runtime.gate_verdict.is_none());
    let report = reference_report(root, &tasks).unwrap();
    apply_reconcile_report(&mut tasks, &report, "after");
    assert!(tasks.tasks[0].task_runtime.gate_verdict.is_none());
    assert_eq!(
        report.reconciled[0].matched_commit_sha,
        git(root, &["rev-parse", "HEAD"])
    );
    assert!(report.completion_verdicts.is_empty());
}

#[test]
fn reverted_cross_prd_delivery_cannot_unlock_selection_or_auto_merge() {
    use crate::coordinator::task_selector::{select_next_ready_task_typed, TaskSelectorConfig};
    let temp = repo();
    let root = temp.path();
    let mut tasks = TaskRegistry::from_value(&json!({"tasks":[
        {"id":"TASK-002","state":"todo","dependencies":["TASK-001"]}
    ], "external_merged_task_ids":["OTHER"]}))
    .unwrap();
    commit(root, "first", "dep", "feat: TASK-001 - prerequisite");
    let report = reference_report(root, &tasks).unwrap();
    apply_reconcile_report(&mut tasks, &report, "before");
    assert!(tasks.external_merged_task_ids.contains("TASK-001"));
    git(root, &["revert", "--no-edit", "HEAD"]);
    assert!(!discover_committed_task_ids(root, "main")
        .unwrap()
        .contains("TASK-001"));
    let mut live = tasks.clone();
    refresh_dependency_evidence(root, "main", &mut live).unwrap();
    let cfg = TaskSelectorConfig {
        default_tool: "tool".into(),
        external_merged_ids: live.external_merged_task_ids.iter().cloned().collect(),
        ..Default::default()
    };
    assert!(select_next_ready_task_typed(&live, &cfg).is_none());
    git(root, &["switch", "-qc", "feature"]);
    commit(root, "second", "dependent", "feat: TASK-002 - dependent");
    git(root, &["switch", "-q", "main"]);
    sync_unmerged_branches(&mut tasks, root, "main").unwrap();
    assert!(!root.join("second").exists());
    git(root, &["merge", "--ff-only", "feature"]);
    let report = reference_report(root, &tasks).unwrap();
    assert!(report.reconciled.is_empty());
    apply_reconcile_report(&mut tasks, &report, "after");
    assert_eq!(
        tasks
            .external_merged_task_ids
            .into_iter()
            .collect::<Vec<_>>(),
        ["OTHER"]
    );
}

#[test]
fn reverting_a_merge_only_withdraws_deliveries_outside_its_mainline() {
    let temp = repo();
    let root = temp.path();
    commit(root, "kept", "base", "feat: TASK-001 - retained");
    git(root, &["switch", "-qc", "feature"]);
    commit(root, "removed", "feature", "feat: TASK-002 - feature");
    git(root, &["switch", "-q", "main"]);
    git(
        root,
        &["merge", "--no-ff", "-m", "Merge feature", "feature"],
    );
    git(root, &["revert", "--no-edit", "-m", "1", "HEAD"]);
    assert_eq!(
        discover_committed_task_ids(root, "main").unwrap(),
        HashSet::from(["TASK-001".to_owned()])
    );
    git(root, &["revert", "--no-edit", "HEAD"]);
    assert_eq!(discover_committed_task_ids(root, "main").unwrap().len(), 2);
}

#[test]
fn uncertain_revert_requires_verification_instead_of_granting_delivery() {
    let temp = repo();
    let root = temp.path();
    commit(root, "file", "before", "feat: TASK-001 - change");
    commit(
        root,
        "file",
        "after",
        "Revert \"feat: TASK-001 - change\"\n\nThis reverts commit abcdef0.",
    );
    let err = reference_report(root, &registry()).unwrap_err().to_string();
    assert!(
        err.contains("verification required") && err.contains("git show"),
        "{err}"
    );
    assert!(discover_committed_task_ids(root, "main").is_err());
}
