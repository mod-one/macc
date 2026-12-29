//! Deterministic infrastructure recovery before spending a provider invocation.
use macc_core::{supervisor::incident::Incident, ProjectPaths, Result};
use std::path::Path;

pub(super) const RESTART_LIMIT: &str = "MACC-CONTEXT-REFRESH-RESTART-LIMIT";

pub(super) fn recover(
    paths: &ProjectPaths,
    incident: &Incident,
    dir: &Path,
) -> Result<Option<Vec<String>>> {
    run(paths, incident, dir, true)
}
pub(super) fn preview(
    paths: &ProjectPaths,
    incident: &Incident,
    dir: &Path,
) -> Result<Option<Vec<String>>> {
    run(paths, incident, dir, false)
}
pub(super) fn native_retry(root: &Path, task: &macc_core::coordinator::model::Task) -> bool {
    use macc_core::session_store::checkpoints::recovery;
    recovery::prelaunch_block(task)
        || recovery::authority_timeout(root, task)
        || recovery::merge_checkpoint_failure(root, task)
}

fn run(
    paths: &ProjectPaths,
    incident: &Incident,
    dir: &Path,
    apply: bool,
) -> Result<Option<Vec<String>>> {
    use macc_core::session_store::checkpoints::recovery;
    let mut roots = Vec::new();
    for task in incident
        .tasks
        .iter()
        .filter(|t| macc_core::supervisor::incident::repair_candidate(t))
    {
        if apply && native_retry(&paths.root, task) {
            roots.push(task);
            continue;
        }
        if task.task_runtime.last_error_code.as_deref() == Some("E903")
            && task
                .task_runtime
                .last_error_message
                .as_deref()
                .is_some_and(|message| {
                    !message.contains("DM_PENDING:")
                        && (message.contains(macc_core::session_store::checkpoints::recovery::CODE)
                            || message.contains("DM_STALE:")
                            || (message.contains("Checkpoint")
                                && message.contains("reconciliation")))
                })
            && (apply
                || macc_core::coordinator::phase_diagnostics::context_refresh_blocked(task)
                || macc_core::coordinator::phase_diagnostics::checkpoint_drift(task))
            && macc_core::session_store::checkpoints::recovery::has_task_checkpoint(
                &paths.root,
                &task.id,
            )?
        {
            roots.push(task);
        }
    }
    if roots.is_empty() {
        return Ok(None);
    }
    let diagnostics: Vec<_> =
        macc_core::session_store::checkpoints::recovery::diagnostics(&paths.root)?
            .into_iter()
            .filter(|d| roots.iter().any(|t| d["task_id"] == t.id))
            .collect();
    super::report::write_json(
        &dir.join("checkpoint-recovery.json"),
        &serde_json::json!(diagnostics),
    )?;
    let mut ids = Vec::new();
    let mut failures = Vec::new();
    let mut first_error = None;
    // A transfer can mutate an assignment. Exclude consumers before doing
    // any work, independently of the order in the incident.
    let mut pending = roots.iter().map(|t| t.id.clone()).collect();
    super::scope::include_dependants(incident, &mut pending);
    for task in roots {
        if task.dependencies.iter().any(|id| pending.contains(id)) {
            continue;
        }
        if !apply
            && macc_core::coordinator::phase_diagnostics::checkpoint_drift(task)
            && !macc_core::coordinator::phase_diagnostics::context_refresh_blocked(task)
        {
            // Diagnostics above are read-only. This is a recurring preflight,
            // not permission to move work or to open another repair cycle.
            ids.push(task.id.clone());
            continue;
        }
        // Transfer missing retained files before moving checkpoint ownership.
        // Conflicts and contract changes remain explicit infrastructure incidents;
        // never ask a source repair agent to bypass them.
        let result = (|| {
            if !apply
                || macc_core::coordinator::phase_diagnostics::context_refresh_blocked(task)
                || task
                    .task_runtime
                    .last_error_message
                    .as_deref()
                    .is_some_and(|m| m.contains("DM_STALE:"))
            {
                return if apply {
                    macc_core::session_store::checkpoints::recovery::ensure_decision_context_ready(
                        &paths.root,
                        &task.id,
                    )
                } else {
                    macc_core::session_store::checkpoints::recovery::preview_decision_context(
                        &paths.root,
                        &task.id,
                    )
                };
            }
            // The coordinator owns the checkout and revalidates the incident
            // under the unblock lock before touching any native Git state.
            if recovery::merge_checkpoint_failure(&paths.root, task) {
                return Ok(());
            }
            let transfer = if recovery::prelaunch_block(task) {
                recovery::recover_prelaunch(&paths.root, task)?
            } else {
                let transfer = recovery::preserve_task_work(&paths.root, &task.id)?;
                recovery::ensure_task_ready(&paths.root, &task.id)?;
                transfer
            };
            super::report::write_json(
                &dir.join(format!("checkpoint-transfer-{}.json", ids.len())),
                &transfer,
            )?;
            Ok(())
        })();
        if let Err(error) = result {
            let message = error.to_string();
            let code = recovery::diagnostic_code(&message);
            let next_action = match code {
                "DM_PENDING" => "Inspect the pending task decision in the Inbox.",
                recovery::SIZE_LIMIT => "Inspect the checkpoint size, mandatory task bytes and configured budget in the error.",
                _ => "Review the reported contract, retained files and worktree ownership before reconciling.",
            };
            failures.push(serde_json::json!({"code":code,"task_id":task.id,"error":message,"work_preserved":true,"next_action":next_action}));
            let mut report = failures[0].clone();
            report["failures"] = serde_json::json!(failures);
            super::report::write_json(&dir.join("checkpoint-recovery-blocked.json"), &report)?;
            // diagnostic_code defaults to drift for unknown errors. Only an
            // explicit task refusal allows another recovery to proceed.
            if !local_refusal(&error) {
                return Err(error);
            }
            first_error.get_or_insert(error);
            continue;
        }
        ids.push(task.id.clone());
    }
    if ids.is_empty() {
        return Err(first_error.unwrap_or_else(|| {
            macc_core::MaccError::Validation("Checkpoint recovery found a dependency cycle".into())
        }));
    }
    Ok(Some(ids))
}

fn local_refusal(error: &macc_core::MaccError) -> bool {
    use macc_core::{session_store::checkpoints::recovery, MaccError};
    match error {
        MaccError::CheckpointWorktreeReview { .. } | MaccError::CheckpointSuperseded { .. } => true,
        MaccError::Validation(message) => {
            let code = message
                .strip_prefix("Session store: ")
                .unwrap_or(message)
                .split_once(':')
                .map(|(code, _)| code);
            matches!(
                code,
                Some(
                    recovery::CODE
                        | recovery::WORKTREE_DRIFT
                        | recovery::SIZE_LIMIT
                        | "DM_PENDING"
                        | "DM_STALE"
                )
            )
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use macc_core::coordinator_storage::{
        CoordinatorSnapshot, CoordinatorStorage, CoordinatorStoragePaths, SqliteStorage,
    };
    fn fixture(conflict: bool) -> (tempfile::TempDir, ProjectPaths, Incident) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.name", "Test"],
            vec!["config", "user.email", "test@example.invalid"],
        ] {
            assert!(
                macc_core::git::run_git_output_mapped(root, &args, "checkpoint fixture")
                    .unwrap()
                    .status
                    .success()
            );
        }
        let paths = ProjectPaths::from_root(root);
        std::fs::create_dir_all(paths.macc_dir.join("state")).unwrap();
        std::fs::write(root.join(".gitignore"), ".macc/\nworktree.prd.json\n").unwrap();
        let prd = serde_json::json!({"tasks":[{"id":"A","acceptance_criteria":["Preserve requirements"]}]});
        std::fs::write(root.join("prd.json"), prd.to_string()).unwrap();
        for args in [vec!["add", "."], vec!["commit", "-m", "base"]] {
            assert!(
                macc_core::git::run_git_output_mapped(root, &args, "checkpoint fixture")
                    .unwrap()
                    .status
                    .success()
            );
        }
        macc_core::save_canonical_config(&paths, &Default::default()).unwrap();
        let migration = macc_core::session_store::migrate(root, false, None).unwrap();
        macc_core::session_store::migrate(root, true, Some(&migration.source_sha256)).unwrap();
        for worker in ["worker-01", "worker-02"] {
            let path = paths.macc_dir.join("worktree").join(worker);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            assert!(macc_core::git::run_git_output_mapped(
                root,
                &[
                    "worktree",
                    "add",
                    "-b",
                    worker,
                    path.to_str().unwrap(),
                    "main"
                ],
                "checkpoint fixture"
            )
            .unwrap()
            .status
            .success());
            macc_core::coordinator::helpers::write_worktree_prd_for_task(
                &root.join("prd.json"),
                "A",
                &path,
            )
            .unwrap();
        }
        let old = paths.macc_dir.join("worktree/worker-01");
        let target = paths.macc_dir.join("worktree/worker-02");
        let identity = macc_core::coordinator::session_identity::identity(
            root,
            &old,
            "A",
            "performer",
            "fake",
            &serde_json::json!({"id":"fake","performer":{"command":"fake","session":{"enabled":true,"scope":"task_role_tool"}}}),
            &macc_core::coordinator::session_identity::SessionRouting {
                tier: "".into(),
                mode: "auto".into(),
            },
        )
        .unwrap();
        macc_core::session_store::checkpoints::prepare(
            root,
            &macc_core::session_store::checkpoints::ContextRequest {
                identity,
                phase: "dev".into(),
            },
        )
        .unwrap();
        std::fs::write(old.join("retained.txt"), "original evidence").unwrap();
        if conflict {
            std::fs::write(target.join("retained.txt"), "different evidence").unwrap();
        }
        let mut task = macc_core::coordinator::model::Task {
            id: "A".into(),
            state: "blocked".into(),
            ..Default::default()
        };
        task.ensure_worktree().worktree_path = Some(target.display().to_string());
        task.ensure_worktree().branch = Some("worker-02".into());
        task.task_runtime.set_last_error_details(
            "E903",
            "checkpoint",
            macc_core::session_store::checkpoints::recovery::CODE,
        );
        let mut snapshot = CoordinatorSnapshot::empty();
        snapshot.registry.tasks.push(task.clone());
        SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths))
            .save_snapshot(&snapshot)
            .unwrap();
        let incident = Incident {
            id: "incident".into(),
            run_id: "run".into(),
            epoch: 1,
            reason: "checkpoint drift".into(),
            tasks: vec![task],
            recent_events: vec![],
            run_status: Some("blocked".into()),
            parked_tasks: vec![],
        };
        (temp, paths, incident)
    }
    #[test]
    fn stale_decision_context_enters_native_recovery_but_cannot_move_a_checkpoint() {
        let (_temp, paths, mut incident) = fixture(false);
        incident.tasks[0].task_runtime.set_last_error_details(
            "E903",
            "precondition",
            "DM_STALE: native decision binding changed",
        );
        let dir = paths.macc_dir.join("log/stale-test");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(recover(&paths, &incident, &dir).is_err());
        assert!(dir.join("checkpoint-recovery-blocked.json").exists());
    }

    #[test]
    fn stopped_supervisor_recovers_retained_evidence_without_an_ai_call() {
        let (_temp, paths, incident) = fixture(false);
        let dir = paths.macc_dir.join("log/recovery-test");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            recover(&paths, &incident, &dir).unwrap(),
            Some(vec!["A".into()])
        );
        assert_eq!(
            std::fs::read(paths.macc_dir.join("worktree/worker-01/retained.txt")).unwrap(),
            std::fs::read(paths.macc_dir.join("worktree/worker-02/retained.txt")).unwrap()
        );
        assert!(dir.join("checkpoint-transfer-0.json").is_file());
    }
    #[test]
    fn supervisor_requeues_fix_with_the_final_checkpoint_and_bounds_repeated_drift() {
        use super::super::{policy, task_requeue};
        use macc_core::{
            coordinator::{decisions as dm, session_identity},
            session_store::checkpoints as cp,
        };
        let (_temp, paths, mut incident) = fixture(false);
        let root = &paths.root;
        let worker = paths.macc_dir.join("worktree/worker-01");
        let mut canonical = macc_core::load_canonical_config(&paths.config_path).unwrap();
        let config = canonical
            .automation
            .coordinator
            .get_or_insert_with(Default::default);
        config.decisions = Some(dm::Policy {
            enabled: true,
            ..Default::default()
        });
        config.reference_branch = Some("main".into());
        config.prd_file = Some("prd.json".into());
        macc_core::save_canonical_config(&paths, &canonical).unwrap();
        let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let mut snapshot = storage.load_snapshot().unwrap();
        let task = &mut snapshot.registry.tasks[0];
        task.ensure_worktree().worktree_path = Some(worker.display().to_string());
        task.ensure_worktree().branch = Some("worker-01".into());
        task.task_runtime.current_phase = Some("fix".into());
        task.task_runtime
            .set_last_error_details("E903", "precondition", cp::recovery::CODE);
        incident.tasks[0] = task.clone();
        storage.save_snapshot(&snapshot).unwrap();
        dm::Store::open(root)
            .unwrap()
            .ensure_plan(root, Path::new("prd.json"), "main", &snapshot.registry)
            .unwrap();
        let dir = paths.macc_dir.join("log/recovery-test");
        std::fs::create_dir_all(&dir).unwrap();
        let ids = recover(&paths, &incident, &dir).unwrap().unwrap();
        let identity=session_identity::identity(root,&worker,"A","performer","fake",
            &serde_json::json!({"id":"fake","performer":{"command":"fake","session":{"enabled":true,"scope":"task_role_tool"}}}),
            &session_identity::SessionRouting{tier:"".into(),mode:"auto".into()}).unwrap();
        let request = cp::ContextRequest {
            identity,
            phase: "fix".into(),
        };
        cp::prepare(root, &request).unwrap();
        let key = policy::recovery_fingerprint(&paths, &incident).unwrap();
        assert!(key.starts_with("context-refresh-v2:"));
        task_requeue::requeue(
            &paths,
            &canonical,
            &ids,
            "supervisor restart: checkpoint one",
            true,
        )
        .unwrap();
        let resumed = storage.load_registry().unwrap();
        assert_eq!(resumed.tasks[0].state, "changes_requested");
        assert_eq!(resumed.tasks[0].branch(), Some("worker-01"));
        let (context, _) = dm::prepare_context(root, "A", "fix", &worker, "resumed-fix")
            .unwrap()
            .unwrap();
        assert!(!context.render().contains("supervisor restart"));
        let prepared = cp::prepare(root, &request).unwrap();
        assert!(prepared.enabled);
        assert_eq!(
            std::fs::read_to_string(worker.join("retained.txt")).unwrap(),
            "original evidence"
        );
        incident.reason = "later timestamp, different checkpoint UUID".into();
        assert_eq!(
            policy::recovery_fingerprint(&paths, &incident).unwrap(),
            key
        );
        assert_eq!(preview(&paths, &incident, &dir).unwrap(), Some(ids.clone()));
        let mut unrelated = incident.tasks[0].clone();
        unrelated.id = "B".into();
        unrelated
            .task_runtime
            .set_last_error_details("E901", "tool", "other failure");
        incident.tasks.push(unrelated);
        assert_eq!(
            policy::recovery_fingerprint(&paths, &incident).unwrap(),
            key
        );

        // A published repair, unlike restart bookkeeping, changes the context.
        // The very first invocation must see that proof and a matching checkpoint.
        let mut snapshot = storage.load_snapshot().unwrap();
        snapshot.registry.tasks[0] = incident.tasks[0].clone();
        storage.save_snapshot(&snapshot).unwrap();
        task_requeue::requeue(&paths, &canonical, &ids, "published repair evidence", false)
            .unwrap();
        let (updated, _) = dm::prepare_context(root, "A", "fix", &worker, "published-fix")
            .unwrap()
            .unwrap();
        assert!(updated.render().contains("published repair evidence"));
        assert_ne!(updated.context_digest, context.context_digest);
        assert!(cp::prepare(root, &request).unwrap().enabled);
    }

    #[test]
    fn native_prelaunch_incident_requeues_the_verified_original_worker() {
        let (_temp, paths, mut incident) = fixture(false);
        let task = &mut incident.tasks[0];
        task.task_runtime.current_phase = Some("dev".into());
        task.task_runtime.completion_kind = Some("error_with_changes".into());
        task.task_runtime.last_error_origin = Some("checkpoint_preflight".into());
        let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let mut snapshot = storage.load_snapshot().unwrap();
        snapshot.registry.tasks[0] = task.clone();
        storage.save_snapshot(&snapshot).unwrap();
        // Telemetry can be newer than the registry used by compare-and-swap.
        task.task_runtime.last_heartbeat = Some("2026-12-14T20:00:00Z".into());
        let dir = paths.macc_dir.join("log/native-prelaunch");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(recover(&paths, &incident, &dir).unwrap().unwrap(), ["A"]);
        let registry = storage.load_registry().unwrap();
        let task = registry.find_task("A").unwrap();
        assert!(task.is_awaiting_same_worktree_retry());
        assert_eq!(task.branch(), Some("worker-01"));
        assert!(!paths
            .macc_dir
            .join("worktree/worker-02/retained.txt")
            .exists());
    }
    #[test]
    fn retained_merge_is_requeued_for_fix_not_delivery_or_fresh_dev() {
        let (_temp, paths, mut incident) = fixture(false);
        let wt = paths.macc_dir.join("worktree/worker-01");
        let git = |dir: &Path, args: &[&str]| {
            let out = macc_core::git::run_git_output_mapped(dir, args, "checkpoint merge fixture")
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        std::fs::create_dir_all(wt.join(".macc")).unwrap();
        std::fs::write(wt.join(".macc/worktree.json"),r#"{"id":"worker-01","slug":"worker-01","tool":"test","branch":"worker-01","base":"main"}"#).unwrap();
        git(&wt, &["add", "retained.txt"]);
        git(&wt, &["commit", "-m", "worker"]);
        git(
            &paths.root,
            &["commit", "--allow-empty", "-m", "integrated"],
        );
        git(&wt, &["merge", "--no-ff", "--no-commit", "main"]);
        std::fs::write(wt.join("retained.txt"), "corrected").unwrap();
        git(&wt, &["add", "retained.txt"]);
        git(&paths.root, &["commit", "--allow-empty", "-m", "advance"]);
        let task = &mut incident.tasks[0];
        task.ensure_worktree().worktree_path = Some(wt.display().to_string());
        task.ensure_worktree().branch = Some("worker-01".into());
        task.task_runtime.current_phase = Some("fix".into());
        task.task_runtime.set_last_error_details(
            "E901",
            "runner",
            "Checkpoint finalization failed: Incomplete Git operation MERGE_HEAD",
        );
        let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let mut snapshot = storage.load_snapshot().unwrap();
        snapshot.registry.tasks[0] = task.clone();
        storage.save_snapshot(&snapshot).unwrap();
        let dir = paths.macc_dir.join("log/native-merge");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(recover(&paths, &incident, &dir).unwrap().unwrap(), ["A"]);
        let config =
            serde_json::from_value(serde_json::json!({"reference_branch":"main"})).unwrap();
        macc_core::service::coordinator_workflow::coordinator_unblock_task(
            &paths,
            Some(&config),
            &Default::default(),
            "A",
            "supervisor restart: checkpoint repair",
        )
        .unwrap();
        let registry = storage.load_registry().unwrap();
        let task = registry.find_task("A").unwrap();
        assert_eq!(
            task.workflow_state(),
            Some(macc_core::coordinator::WorkflowState::ChangesRequested)
        );
        assert_eq!(task.branch(), Some("worker-01"));
        assert_eq!(
            std::fs::read_to_string(wt.join("retained.txt")).unwrap(),
            "corrected"
        );
        assert!(!macc_core::git::rev_parse_verify(&wt, "MERGE_HEAD").unwrap());
    }

    #[test]
    fn unrelated_human_decision_stays_blocked_during_checkpoint_recovery() {
        let (_temp, paths, mut incident) = fixture(false);
        let mut pending = incident.tasks[0].clone();
        pending.id = "EXTERNAL".into();
        pending.task_runtime.set_last_error_details(
            "E903",
            "decisions",
            "DM_PENDING: requires device approval",
        );
        incident.tasks.push(pending);
        let dir = paths.macc_dir.join("checkpoint-test");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(recover(&paths, &incident, &dir).unwrap().unwrap(), ["A"]);
    }

    #[test]
    fn retained_conflict_does_not_veto_independent_native_retry() {
        let (_temp, paths, mut incident) = fixture(true);
        let mut b = macc_core::coordinator::model::Task {
            id: "B".into(),
            state: "blocked".into(),
            ..Default::default()
        };
        b.task_runtime
            .set_last_error_details("E903", "checkpoint", "MACC_SESSION_AUTHORITY_BUSY");
        let mut child = b.clone();
        child.id = "C".into();
        child.dependencies = vec!["A".into()];
        incident.tasks.insert(0, child);
        incident.tasks.push(b);
        let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let mut snapshot = storage.load_snapshot().unwrap();
        snapshot.registry.tasks = incident.tasks.clone();
        storage.save_snapshot(&snapshot).unwrap();
        let dir = paths.macc_dir.join("log/mixed-checkpoints");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(recover(&paths, &incident, &dir).unwrap().unwrap(), ["B"]);
        assert!(dir.join("checkpoint-recovery-blocked.json").exists());
        assert!(!local_refusal(&macc_core::MaccError::Validation(
            "Session store: database unavailable".into()
        )));
    }

    #[test]
    fn conflicting_retained_evidence_produces_a_specific_durable_diagnostic() {
        let (_temp, paths, incident) = fixture(true);
        let dir = paths.macc_dir.join("log/recovery-test");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(recover(&paths, &incident, &dir).is_err());
        let report: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.join("checkpoint-recovery-blocked.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(report["work_preserved"], true);
        assert!(report["error"].as_str().unwrap().contains("conflicts"));
    }

    #[test]
    fn context_refresh_budget_survives_new_run_and_checkpoint_ids_and_previews_without_transfer() {
        use super::super::policy;
        use macc_core::session_store::checkpoints::recovery as native;
        let (_temp, paths, mut incident) = fixture(false);
        let dir = paths.macc_dir.join("log/budget-test");
        std::fs::create_dir_all(&dir).unwrap();
        recover(&paths, &incident, &dir).unwrap().unwrap();
        let task = &mut incident.tasks[0];
        task.task_runtime
            .set_last_error_details("E903", "decision_context_refresh", native::CODE);
        task.task_runtime.current_phase = Some("dev".into());
        task.task_runtime
            .extra
            .insert("decision_wait".into(), serde_json::json!("context_refresh"));
        let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let mut snapshot = storage.load_snapshot().unwrap();
        snapshot.registry.tasks[0] = task.clone();
        storage.save_snapshot(&snapshot).unwrap();
        let fingerprint = policy::recovery_fingerprint(&paths, &incident).unwrap();
        assert!(fingerprint.starts_with("context-refresh-v2:"));
        let mut ledger = policy::Ledger::default();
        ledger
            .restarts
            .insert(policy::crash_fingerprint(&incident), 1);
        assert_eq!(
            ledger.restarts.get(&fingerprint),
            None,
            "legacy budgets allow one native migration attempt"
        );
        ledger.restarts.insert(fingerprint.clone(), 1);
        incident.id = "another-incident".into();
        incident.run_id = "another-run".into();
        incident.epoch += 1;
        incident.reason = "same native fault with a different outer message".into();
        assert_eq!(
            policy::recovery_fingerprint(&paths, &incident).unwrap(),
            fingerprint
        );
        // A code-only native context refresh must use the strict preview branch,
        // never transfer historical files when a restart is no longer permitted.
        std::fs::write(
            paths.macc_dir.join("worktree/worker-01/retained.txt"),
            "changed historical evidence",
        )
        .unwrap();
        let before = macc_core::session_store::inspect(&paths.root).unwrap();
        assert_eq!(
            preview(&paths, &incident, &dir).unwrap(),
            Some(vec!["A".into()])
        );
        let after = macc_core::session_store::inspect(&paths.root).unwrap();
        assert_eq!(
            serde_json::to_value(before).unwrap(),
            serde_json::to_value(after).unwrap(),
            "budget inspection must not alter checkpoint or session state"
        );
        assert_eq!(
            std::fs::read_to_string(paths.macc_dir.join("worktree/worker-02/retained.txt"))
                .unwrap(),
            "original evidence"
        );
        let before_revision = native::revision(&paths.root, &["A".into()]).unwrap();
        let id = before_revision[0]["id"].as_str().unwrap();
        let reconciliation = native::reconcile(&paths.root, id, None).unwrap();
        native::reconcile(&paths.root, id, reconciliation["current_sha256"].as_str()).unwrap();
        assert_ne!(
            native::revision(&paths.root, &["A".into()]).unwrap(),
            before_revision
        );
        let same = policy::recovery_fingerprint(&paths, &incident).unwrap();
        assert_eq!(
            same, fingerprint,
            "new checkpoint UUID and validation metadata cannot grant another restart"
        );
        assert!(ledger.restarts[&same] >= policy::MAX_RESTARTS_PER_FINGERPRINT);
        incident.tasks[0].task_runtime.set_last_error_details(
            "E103",
            "output_protocol",
            "missing result",
        );
        assert_eq!(
            policy::recovery_fingerprint(&paths, &incident).unwrap(),
            policy::crash_fingerprint(&incident),
            "other failures retain their existing restart policy"
        );
    }
}

/// A diagnosis may identify native context recovery without authorizing source changes.
/// Native evidence, not a model-provided shell command, decides whether to act.
pub(super) fn after_diagnosis(
    paths: &ProjectPaths,
    incident: &Incident,
    dir: &Path,
) -> Result<Option<Vec<String>>> {
    let diagnostics = macc_core::session_store::checkpoints::recovery::diagnostics(&paths.root)?;
    let roots: Vec<_> = incident
        .tasks
        .iter()
        .filter(|t| macc_core::supervisor::incident::repair_candidate(t))
        .collect();
    if roots.is_empty()
        || !roots.iter().all(|t| {
            diagnostics.iter().any(|d| {
                d["task_id"] == t.id
                    && d["diagnostic"]["needs_context_update"] == true
                    && d["diagnostic"]["requires_contract_review"] == false
            })
        })
    {
        return Ok(None);
    }
    let mut ids = Vec::new();
    for task in roots {
        macc_core::session_store::checkpoints::recovery::ensure_decision_context_ready(
            &paths.root,
            &task.id,
        )?;
        ids.push(task.id.clone());
    }
    super::report::write_json(
        &dir.join("checkpoint-context-recovered.json"),
        &serde_json::json!({"tasks":ids,"acceptance_inferred":false}),
    )?;
    Ok(Some(ids))
}
