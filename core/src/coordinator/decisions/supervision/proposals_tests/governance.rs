use super::*;

#[test]
fn native_proposal_preserves_requirement_governance_and_inherited_risk() {
    let (tmp, mut store, plan, _, mut p) = crate::coordinator::decisions::tests::fixture();
    p.human_question_min_risk = Consultation::Critical;
    p.governance_rules.push(GovernanceRule {
        id: "supported-environment".into(),
        requirement_refs: vec!["R-WINDOWS".into()],
        minimum_risk: Risk::High,
        mandatory_human: true,
        ..Default::default()
    });
    let paths = crate::ProjectPaths::from_root(tmp.path());
    let mut config = crate::load_canonical_config(&paths.config_path).unwrap();
    config.automation.coordinator.as_mut().unwrap().decisions = Some(p.clone());
    crate::save_canonical_config(&paths, &config).unwrap();
    let request: Request = serde_json::from_value(json!({
        "idempotency_key":"governed-instruction", "task_id":"A", "kind":"intervention", "risk":"high",
        "scope":"requirements", "requirement_refs":["R-WINDOWS"], "affected_paths":["src/windows"],
        "impact":{"shared_contract":true,"security_privacy":true,"evidence":["Supported environment contract"]},
        "question":"Provide the supported environment", "investigated":["Read the declared environment requirement"],
        "recommendation":"Keep supported environment verification as future work",
        "intervention":{"action":"Provide the supported environment","inaccessible_reason":"The worker cannot provision it","expected_result":"The environment is available"}
    })).unwrap();
    let source = store.submit(&plan, request, "worker", "agent", &p).unwrap();
    store
        .answer_details(
            &source.id,
            source.version,
            &AnswerInput {
                response_mode: Some(AnswerMode::Custom),
                text: "Use the existing environment; defer verification without approving it"
                    .into(),
                ..Default::default()
            },
            "Human",
            &p,
        )
        .unwrap();
    let context = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    deliver(&mut store, &context);
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &replan(&plan, &context))
        .unwrap();
    let job = store.supervised_response(&context.job.id).unwrap();
    assert_eq!(job.status, "awaiting_approval", "{}", job.detail);
    let child = store
        .decision(job.proposal_decision_id.as_deref().unwrap())
        .unwrap();
    assert_eq!(child.status, "pending_human");
    assert_eq!(
        child.request.requirement_refs,
        source.request.requirement_refs
    );
    assert_eq!(child.request.affected_paths, source.request.affected_paths);
    assert_eq!(child.request.scope, source.request.scope);
    assert_eq!(child.request.impact, source.request.impact);
    assert!(child.effective_risk >= source.effective_risk);
    assert!(child.policy_reason.contains("Mandatory"));
    assert_eq!(
        store.plan(&plan.id).unwrap().graph_version,
        plan.graph_version
    );
    let mut critical = context.job.clone();
    critical.original.effective_risk = Risk::Critical;
    let inherited = proposal_request(
        &store,
        &critical,
        &proposal(&context, SupervisorResponseAction::Clarify),
    )
    .unwrap();
    assert_eq!(inherited.risk, Risk::Critical);
    store.verify().unwrap();
}

#[test]
fn replacing_answer_retires_unapplied_children_and_unblocks_fresh_context() {
    for answered_without_patch in [false, true] {
        let (_tmp, mut store, plan, context) = fixture();
        deliver(&mut store, &context);
        store
            .complete_supervisor_response(&context.job.id, "supervisor", &replan(&plan, &context))
            .unwrap();
        if answered_without_patch {
            approve(&mut store, &context, false);
        }
        let old_job = store.supervised_response(&context.job.id).unwrap();
        let old_child = store
            .decision(old_job.proposal_decision_id.as_deref().unwrap())
            .unwrap();
        let new_text = "Use the revised environment and retain verification obligations";
        store
            .answer_details(
                &context.job.decision_id,
                context.job.answer_version,
                &AnswerInput {
                    response_mode: Some(AnswerMode::Custom),
                    text: new_text.into(),
                    ..Default::default()
                },
                "Human",
                &policy(&store.root).unwrap(),
            )
            .unwrap();
        store.reconcile_supervisor_responses().unwrap();
        let retired = store.decision(&old_child.id).unwrap();
        assert_eq!(retired.status, "superseded");
        assert_eq!(retired.version, old_child.version + 1);
        assert_eq!(retired.resolution, old_child.resolution);
        assert_eq!(
            store.supervised_response(&old_job.id).unwrap().status,
            "superseded"
        );
        store.reconcile_supervisor_responses().unwrap();
        assert_eq!(
            store.decision(&old_child.id).unwrap().version,
            retired.version
        );
        let next = store
            .claim_supervisor_response("supervisor")
            .unwrap()
            .unwrap();
        deliver(&mut store, &next);
        store
            .complete_supervisor_response(&next.job.id, "supervisor", &replan(&plan, &next))
            .unwrap();
        approve(&mut store, &next, true);
        store.reconcile_supervisor_responses().unwrap();
        let current = store.plan(&plan.id).unwrap();
        let worker = store
            .context(
                &current,
                "A",
                "new-instruction",
                "dev",
                &policy(&store.root).unwrap(),
            )
            .unwrap();
        assert!(worker.render().contains(new_text));
        assert!(!worker
            .bindings
            .iter()
            .any(|binding| binding.id == old_child.id));
        store.verify().unwrap();
    }
}

#[test]
fn policy_supersession_retires_unapplied_child_but_preserves_committed_authority() {
    for committed in [false, true] {
        let (tmp, mut store, plan, context) = fixture();
        deliver(&mut store, &context);
        store
            .complete_supervisor_response(&context.job.id, "supervisor", &replan(&plan, &context))
            .unwrap();
        if committed {
            approve(&mut store, &context, true);
        }
        let old_job = store.supervised_response(&context.job.id).unwrap();
        let child = store
            .decision(old_job.proposal_decision_id.as_deref().unwrap())
            .unwrap();
        let graph = store.plan(&plan.id).unwrap().graph;
        let paths = crate::ProjectPaths::from_root(tmp.path());
        let mut config = crate::load_canonical_config(&paths.config_path).unwrap();
        config
            .automation
            .coordinator
            .as_mut()
            .unwrap()
            .decisions
            .as_mut()
            .unwrap()
            .human_question_min_risk = Consultation::Critical;
        crate::save_canonical_config(&paths, &config).unwrap();
        store.reconcile_supervisor_responses().unwrap();
        let job = store.supervised_response(&context.job.id).unwrap();
        assert_eq!(job.status, "superseded");
        let retired = store.decision(&child.id).unwrap();
        if committed {
            assert_eq!(retired, child);
            assert!(job.detail.contains("Committed effects"));
        } else {
            assert_eq!(retired.status, "superseded");
            assert_eq!(retired.version, child.version + 1);
        }
        assert_eq!(store.plan(&plan.id).unwrap().graph, graph);
        store.reconcile_supervisor_responses().unwrap();
        assert_eq!(store.supervised_response(&job.id).unwrap(), job);
        store.verify().unwrap();
    }
}
