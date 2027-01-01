//! Replace a misclassified delivery criterion only after the actual question
//! has a durable owner. This transition never changes workflow state.
use super::*;
use crate::coordinator::{phase_diagnostics, resume_check::Category};

impl DiagnosisSnapshot {
    pub fn ask_owner(
        &self,
        root: &Path,
        config: Option<&CoordinatorConfig>,
        reported: &Task,
        question: &dm::OwnerQuestion,
    ) -> Result<dm::Decision> {
        let paths = ProjectPaths::from_root(root);
        let _queue = crate::fs_lock::AdvisoryLock::acquire(
            &paths.macc_dir.join("state/prd-queue.lock"),
            Duration::ZERO,
            "bind owner question",
        )?;
        let _unblock = crate::fs_lock::AdvisoryLock::acquire(
            &paths.macc_dir.join("state/unblock.lock"),
            Duration::ZERO,
            "bind owner question",
        )?;
        let original = self
            .0
            .get(&reported.id)
            .ok_or_else(|| error("Missing diagnosis scope"))?;
        let prd = crate::prd_queue::active_path(root, config, None)?;
        let args = storage_args(config, &CoordinatorEnvConfig::default());
        let mut registry =
            TaskRegistry::from_value(&state::coordinator_state_registry_load(root, &args)?)?;
        let task = registry
            .find_task_mut(&reported.id)
            .ok_or_else(|| error("Task disappeared during diagnosis"))?;
        let contract = binding::read_contract(&prd, &task.id)?;
        let head = crate::git::head_commit(&binding::candidate(root, task)?)?;
        let rt = &task.task_runtime;
        if question.task_id != task.id
            || task.state != "blocked"
            || task.is_human_approval_gate()
            || task.blocked_on_external.is_some()
            || phase_diagnostics::decision_wait_id(task).is_some()
            || rt.pid.is_some()
            || (!rt.unmet_preconditions.is_empty()
                && !phase_diagnostics::retained_fix_obstacle(task))
            || rt.resume_checks != reported.task_runtime.resume_checks
            || binding::anchor(&prd, task, &contract, Some(head))? != original.anchor
        {
            return Err(error(
                "Owner question requires the unchanged stopped task without competing gates",
            ));
        }
        // Older supervisors could turn an entire acceptance test into a manual
        // access request on E902. Never retire actual access or approval gates.
        for check in &rt.resume_checks {
            let packet = load(root, check)?;
            if rt.last_error_code.as_deref() != Some("E902")
                || rt.completion_kind.as_deref() != Some("error_with_changes")
                || check.category != Category::ExternalAction
                || packet.proposal.decision.is_some()
                || packet.proposal.verifier.is_some()
                || !contract["acceptance_criteria"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|v| v == &check.criterion))
                || binding::version(root, &prd, task, &packet.proposal)? != packet.binding
            {
                return Err(error("An independent prerequisite still applies"));
            }
        }
        let decision = question.submit(root, &dm::digest(&contract))?;
        if decision.status == "pending_human" && !rt.resume_checks.is_empty() {
            task.task_runtime.resume_checks.clear();
            state::coordinator_state_registry_save(root, &args, &registry.to_value()?)?;
        }
        Ok(decision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> (
        tempfile::TempDir,
        CoordinatorConfig,
        Task,
        dm::OwnerQuestion,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for args in [
            vec!["init", "-b", "main"],
            vec![
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--allow-empty",
                "-m",
                "base",
            ],
        ] {
            assert!(
                crate::git::run_git_output_mapped(root, &args, "owner question fixture")
                    .unwrap()
                    .status
                    .success()
            );
        }
        let paths = ProjectPaths::from_root(root);
        std::fs::create_dir_all(&paths.macc_dir).unwrap();
        let mut cfg = crate::config::CanonicalConfig::default();
        let c = CoordinatorConfig {
            prd_file: Some("prd.json".into()),
            reference_branch: Some("main".into()),
            decisions: Some(dm::Policy {
                enabled: true,
                human_question_min_risk: dm::Consultation::NeverAsk,
                ..Default::default()
            }),
            ..Default::default()
        };
        cfg.automation.coordinator = Some(c.clone());
        std::fs::write(paths.config_path, cfg.to_yaml().unwrap()).unwrap();
        let graph = json!({"tasks":[{"id":"A","acceptance_criteria":["Verify all outcomes"],"state":"blocked",
            "task_runtime":{"last_error_code":"E902","completion_kind":"error_with_changes"}}]});
        std::fs::write(root.join("prd.json"), graph.to_string()).unwrap();
        state::coordinator_state_registry_save(root, &Default::default(), &graph).unwrap();
        let task = dm::registry(root).unwrap().tasks.remove(0);
        let question = dm::OwnerQuestion {
            task_id: "A".into(),
            topic: "expiry-rule".into(),
            question: "Who owns expiry?".into(),
            context: "The specification names two actors".into(),
            investigated: vec!["Read the contract".into()],
            recommendation: "Retain existing limits".into(),
        };
        (tmp, c, task, question)
    }

    #[test]
    fn retained_fix_question_preserves_work_and_does_not_override_a_second_gate() {
        let (tmp, c, mut task, q) = fixture();
        let root = tmp.path();
        let worker = root.join(".macc/worktree/worker-01");
        assert!(crate::git::run_git_output_mapped(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "ai/test/worker-01",
                worker.to_str().unwrap()
            ],
            "fixture"
        )
        .unwrap()
        .status
        .success());
        std::fs::create_dir_all(worker.join(".macc")).unwrap();
        std::fs::write(worker.join(".macc/worktree.json"),json!({"id":"worker-01","slug":"worker-01","tool":"test","base":"main","branch":"ai/test/worker-01"}).to_string()).unwrap();
        task.worktree = Some(crate::coordinator::model::TaskWorktree {
            worktree_path: Some(worker.display().to_string()),
            branch: Some("ai/test/worker-01".into()),
            ..Default::default()
        });
        let rt = &mut task.task_runtime;
        rt.current_phase = Some("fix".into());
        rt.last_error_code = Some("E903".into());
        rt.last_error_origin = Some("precondition".into());
        rt.completion_kind = Some("precondition_unmet".into());
        rt.unmet_preconditions = vec!["E903: ambiguous rule".into(), "external gate".into()];
        let ask = |task: &Task| {
            state::coordinator_state_registry_save(
                root,
                &Default::default(),
                &json!({"tasks":[task]}),
            )
            .unwrap();
            DiagnosisSnapshot::capture(root, Some(&c), std::slice::from_ref(task)).ask_owner(
                root,
                Some(&c),
                task,
                &q,
            )
        };
        assert!(ask(&task).is_err());
        task.task_runtime.unmet_preconditions.pop();
        let d = ask(&task).unwrap();
        assert_eq!(d.status, "pending_human");
        assert_eq!(ask(&task).unwrap().id, d.id);
        let held = dm::registry(root).unwrap().tasks.remove(0);
        assert_eq!(held.state, "blocked");
        assert_eq!(
            held.task_runtime.unmet_preconditions,
            task.task_runtime.unmet_preconditions
        );
    }

    #[test]
    fn owner_question_replaces_only_a_misclassified_acceptance_wait_and_cannot_self_answer() {
        let (tmp, c, task, mut question) = fixture();
        let root = tmp.path();
        let snap = DiagnosisSnapshot::capture(root, Some(&c), std::slice::from_ref(&task));
        let proposal: Proposal = serde_json::from_value(
            json!({"task_id":"A","phase":"dev","category":"external_action",
            "target":"all outcomes","criterion":"Verify all outcomes"}),
        )
        .unwrap();
        snap.register(root, Some(&c), &[proposal]).unwrap();
        let task = dm::registry(root).unwrap().tasks.remove(0);
        assert_eq!(task.task_runtime.resume_checks.len(), 1);
        let d = snap.ask_owner(root, Some(&c), &task, &question).unwrap();
        assert_eq!(d.status, "pending_human");
        assert!(d.is_owner_question());
        let next = dm::registry(root).unwrap().tasks.remove(0);
        assert!(next.task_runtime.resume_checks.is_empty());
        assert_eq!(next.state, "blocked");
        let (mut store, plan) = dm::active_plan(root).unwrap();
        let policy = dm::policy(root).unwrap();
        store.reevaluate_pending(&plan, &policy).unwrap();
        assert!(store.resolve_delegated(&d.id, &policy).is_err());
        assert_eq!(dm::pending_for_task(root, "A").unwrap().unwrap().id, d.id);
        question.question = "Rephrased question about the same topic".into();
        assert_eq!(
            snap.ask_owner(root, Some(&c), &next, &question).unwrap().id,
            d.id
        );
        assert_eq!(store.decisions(&plan.id).unwrap().len(), 1);
        let answered = store
            .answer_structured(
                &d.id,
                d.version,
                "Only the author",
                None,
                "owner",
                false,
                &policy,
            )
            .unwrap();
        assert_eq!(answered.status, "resolved");
        assert!(dm::pending_for_task(root, "A").unwrap().is_none());
        assert_eq!(
            snap.ask_owner(root, Some(&c), &next, &question)
                .unwrap()
                .status,
            "resolved"
        );
        assert_eq!(dm::registry(root).unwrap().tasks[0].state, "blocked");
        store
            .revoke(&answered.id, answered.version, "owner", "Withdraw answer")
            .unwrap();
        let renewed = snap.ask_owner(root, Some(&c), &next, &question).unwrap();
        assert_ne!(renewed.id, answered.id);
        assert_eq!(renewed.status, "pending_human");
        assert_eq!(
            snap.ask_owner(root, Some(&c), &next, &question).unwrap().id,
            renewed.id
        );
    }

    #[test]
    fn owner_question_cannot_replace_access_or_a_changed_contract() {
        let (tmp, c, task, q) = fixture();
        let root = tmp.path();
        let snap = DiagnosisSnapshot::capture(root, Some(&c), std::slice::from_ref(&task));
        let proposal: Proposal = serde_json::from_value(
            json!({"task_id":"A","phase":"dev","category":"external_action",
            "target":"runner","criterion":"Provide access"}),
        )
        .unwrap();
        snap.register(root, Some(&c), &[proposal]).unwrap();
        let task = dm::registry(root).unwrap().tasks.remove(0);
        assert!(snap.ask_owner(root, Some(&c), &task, &q).is_err());
        assert_eq!(
            dm::registry(root).unwrap().tasks[0]
                .task_runtime
                .resume_checks
                .len(),
            1
        );
        std::fs::write(
            root.join("prd.json"),
            r#"{"tasks":[{"id":"A","title":"changed"}]}"#,
        )
        .unwrap();
        assert!(snap
            .ask_owner(root, Some(&c), &task, &q)
            .unwrap_err()
            .to_string()
            .contains("unchanged stopped task"));
    }
}
