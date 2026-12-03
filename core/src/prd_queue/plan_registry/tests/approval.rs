use super::*;

fn request(root: &Path, store: &mut Store, plan: &Plan) -> dm::Decision {
    let request = serde_json::from_value(json!({
        "idempotency_key":"retained-approval", "task_id":"T", "kind":"decision", "risk":"high",
        "question":"Apply this exact retained contract revision?",
        "investigated":["The retained PRD needs a reviewed contract change"],
        "recommendation":"Apply the displayed revision", "recommended_option_id":"apply",
        "options":[{"id":"apply", "label":"Approve exact revision"}],
        "proposed_patch":patch(plan)
    }))
    .unwrap();
    let decision = store
        .submit(
            plan,
            request,
            "agent:T",
            "agent",
            &dm::policy(root).unwrap(),
        )
        .unwrap();
    assert_eq!(decision.status, "pending_human");
    decision
}

fn answer() -> dm::AnswerInput {
    dm::AnswerInput {
        response_mode: Some(dm::AnswerMode::Structured),
        option: Some("apply".into()),
        text: "Approve the displayed retained contract revision".into(),
        apply_patch: true,
        ..Default::default()
    }
}

#[test]
fn retained_approval_uses_exact_registry_even_when_active_task_id_collides() {
    let (temp, mut store, plan, _) = fixture();
    let root = temp.path();
    let active = dm::registry(root).unwrap();
    let retained = registry_for_plan(root, &plan).unwrap();
    let pending = request(root, &mut store, &plan);
    let result = store
        .answer_details(
            &pending.id,
            pending.version,
            &answer(),
            "Operator",
            &dm::policy(root).unwrap(),
        )
        .unwrap();
    assert_eq!(result.status, "resolved");
    assert!(result.resolution.unwrap().patch_applied);
    assert_eq!(
        store.plan(&plan.id).unwrap().graph_version,
        plan.graph_version + 1
    );
    store.project_selected(root, Some(&plan.id)).unwrap();
    let saved = registry_for_plan(root, &store.plan(&plan.id).unwrap()).unwrap();
    assert_eq!(
        saved.tasks[0].title.as_deref(),
        Some("Reconciled retained contract")
    );
    assert_eq!(saved.tasks[0].state, "blocked");
    assert_eq!(saved.tasks[0].task_runtime, retained.tasks[0].task_runtime);
    assert_eq!(load(root).unwrap().next, 1);
    assert_registry_unchanged(dm::registry(root).unwrap(), &active);
}

#[test]
fn retained_approval_rejects_drift_foreign_identity_stale_revision_and_protected_work() {
    for case in [
        "identity",
        "source",
        "reference",
        "revision",
        "merged",
        "running",
    ] {
        let (temp, mut store, plan, _) = fixture();
        let root = temp.path();
        let active = dm::registry(root).unwrap();
        let pending = request(root, &mut store, &plan);
        let mut input = answer();
        match case {
            "identity" | "merged" | "running" => {
                let mut progress = load(root).unwrap();
                let retained = progress.continuity.parked.get_mut(&0).unwrap();
                match case {
                    "identity" => {
                        retained
                            .extra
                            .insert("decision_plan_id".into(), json!("foreign"));
                    }
                    "merged" => retained.tasks[0].state = "merged".into(),
                    "running" => {
                        retained.tasks[0].task_runtime.pid = Some(std::process::id() as i64)
                    }
                    _ => unreachable!(),
                }
                save(root, &progress).unwrap();
            }
            "source" => {
                std::fs::write(
                    root.join("a.json"),
                    br#"{"tasks":[{"id":"T","title":"Unreviewed source change"}]}"#,
                )
                .unwrap();
            }
            "reference" => {
                let mut config = configuration(root).unwrap();
                config
                    .automation
                    .coordinator
                    .as_mut()
                    .unwrap()
                    .reference_branch = Some("other".into());
                std::fs::write(root.join(".macc/macc.yaml"), config.to_yaml().unwrap()).unwrap();
            }
            "revision" => {
                let mut stale = patch(&plan);
                stale.base_graph_version = plan.graph_version - 1;
                input.patch = Some(stale);
            }
            _ => unreachable!(),
        }
        let before = store.plan(&plan.id).unwrap();
        let queue_before = std::fs::read(super::super::super::state_path(root)).unwrap();
        let error = store
            .answer_details(
                &pending.id,
                pending.version,
                &input,
                "Operator",
                &dm::policy(root).unwrap(),
            )
            .unwrap_err();
        let message = error.to_string();
        let expected = match case {
            "identity" => "identity mismatch",
            "source" => "source drift",
            "reference" => "reference branch changed",
            "revision" => "Stale graph version",
            "merged" => "merged",
            "running" => "Active task",
            _ => unreachable!(),
        };
        assert!(message.contains(expected), "{case}: {message}");
        assert_eq!(
            store.plan(&plan.id).unwrap(),
            before,
            "{case}: graph changed on rejection"
        );
        assert_eq!(
            store.decision(&pending.id).unwrap(),
            pending,
            "{case}: answer persisted on rejection"
        );
        assert_eq!(
            std::fs::read(super::super::super::state_path(root)).unwrap(),
            queue_before,
            "{case}: queue changed on rejection"
        );
        assert_registry_unchanged(dm::registry(root).unwrap(), &active);
    }
}
