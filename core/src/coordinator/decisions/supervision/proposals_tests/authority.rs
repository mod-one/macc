use super::*;

#[test]
fn native_answer_rejects_stale_supervisor_proposal_before_graph_commit() {
    let (tmp, mut store, plan, context) = fixture();
    deliver(&mut store, &context);
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &replan(&plan, &context))
        .unwrap();
    let job = store.supervised_response(&context.job.id).unwrap();
    let child = store
        .decision(job.proposal_decision_id.as_deref().unwrap())
        .unwrap();
    transaction::update(
        &crate::ProjectPaths::from_root(tmp.path()),
        None,
        |config| {
            config.automation.coordinator.as_mut().unwrap().max_parallel = Some(3);
            Ok(())
        },
    )
    .unwrap();
    let result = store.answer_details(
        &child.id,
        child.version,
        &AnswerInput {
            response_mode: Some(AnswerMode::Structured),
            option: Some("apply".into()),
            text: "Apply".into(),
            apply_patch: true,
            ..Default::default()
        },
        "Human",
        &policy(&store.root).unwrap(),
    );
    assert!(result.unwrap_err().to_string().contains("context changed"));
    assert_eq!(store.decision(&child.id).unwrap(), child);
    assert_eq!(
        store.plan(&plan.id).unwrap().graph_version,
        plan.graph_version
    );
    // A changed context must not prevent a free reply to the stale proposal.
    let response = store
        .answer_details(
            &child.id,
            child.version,
            &AnswerInput {
                response_mode: Some(AnswerMode::Custom),
                text: "Revise the proposal".into(),
                ..Default::default()
            },
            "Human",
            &policy(&store.root).unwrap(),
        )
        .unwrap();
    assert_eq!(response.status, "awaiting_supervisor");
}

#[test]
fn public_intake_cannot_forge_the_native_supervisor_origin() {
    let (_tmp, mut store, plan, context) = fixture();
    deliver(&mut store, &context);
    let response = replan(&plan, &context);
    let request = proposal_request(&store, &context.job, &response).unwrap();
    let p = policy(&store.root).unwrap();
    let err = store
        .submit(
            &plan,
            request.clone(),
            "performer",
            "supervisor_reconciliation",
            &p,
        )
        .unwrap_err();
    assert!(err.to_string().contains("reserved for native"));
    // Forging only the native topic under an allowed performer origin also fails.
    assert!(store
        .submit(&plan, request, "performer", "agent", &p)
        .is_err());
    assert_eq!(
        store.plan(&plan.id).unwrap().graph_version,
        plan.graph_version
    );
}

#[test]
fn never_ask_applies_native_replan_without_fabricating_human_approval() {
    let (tmp, mut store, plan, _, mut p) = crate::coordinator::decisions::tests::fixture();
    p.human_question_min_risk = Consultation::NeverAsk;
    transaction::update(
        &crate::ProjectPaths::from_root(tmp.path()),
        None,
        |config| {
            config.automation.coordinator.as_mut().unwrap().decisions = Some(p.clone());
            Ok(())
        },
    )
    .unwrap();
    let request = serde_json::from_value(json!({"idempotency_key":"external", "task_id":"A", "kind":"intervention", "question":"Which available environment?", "investigated":["Read the requirements"], "recommendation":"Retain the production verification", "intervention":{"action":"Describe the environment", "inaccessible_reason":"External desktop unavailable", "expected_result":"Operator instruction"}})).unwrap();
    let question = store.submit(&plan, request, "worker", "agent", &p).unwrap();
    store
        .answer_details(
            &question.id,
            question.version,
            &AnswerInput {
                response_mode: Some(AnswerMode::Custom),
                text: "Use the existing environment without declaring verification passed".into(),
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
    assert_eq!(job.status, "applied", "{}", job.detail);
    let child = store
        .decision(job.proposal_decision_id.as_deref().unwrap())
        .unwrap();
    assert_eq!(child.resolution.unwrap().origin, "delegated_autonomous");
    assert_eq!(
        store.plan(&plan.id).unwrap().graph_version,
        plan.graph_version + 1
    );
    assert_eq!(
        store.decision(&job.decision_id).unwrap().resolution,
        context.job.original.resolution
    );
}

#[test]
fn clarification_reply_needs_supervisor_effects_then_completes_the_parent() {
    let (_tmp, mut store, _plan, context) = fixture();
    deliver(&mut store, &context);
    let mut response = proposal(&context, SupervisorResponseAction::Clarify);
    response.clarification =
        Some("Which existing environment should implementation target?".into());
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &response)
        .unwrap();
    let job = store.supervised_response(&context.job.id).unwrap();
    let child = store
        .decision(job.proposal_decision_id.as_deref().unwrap())
        .unwrap();
    let exact = "Use the existing Linux environment. Windows acceptance remains unverified.";
    store
        .answer_details(
            &child.id,
            child.version,
            &AnswerInput {
                response_mode: Some(AnswerMode::Custom),
                text: exact.into(),
                ..Default::default()
            },
            "Human",
            &policy(&store.root).unwrap(),
        )
        .unwrap();
    store.reconcile_supervisor_responses().unwrap();
    assert_eq!(
        store.decision(&context.job.decision_id).unwrap().status,
        "awaiting_supervisor"
    );
    let followup = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    assert_eq!(
        followup.job.original.resolution.as_ref().unwrap().text,
        exact
    );
    let original: Value = serde_json::from_str(&followup.job.original.request.context).unwrap();
    assert_eq!(
        original["original_response"]["text"],
        context.job.original.resolution.as_ref().unwrap().text
    );
    deliver(&mut store, &followup);
    store
        .complete_supervisor_response(
            &followup.job.id,
            "supervisor",
            &proposal(&followup, SupervisorResponseAction::Context),
        )
        .unwrap();
    assert_eq!(
        store.decision(&context.job.decision_id).unwrap().status,
        "awaiting_supervisor"
    );
    approve(&mut store, &followup, false);
    store.reconcile_supervisor_responses().unwrap();
    store.reconcile_supervisor_responses().unwrap();
    let parent = store.decision(&context.job.decision_id).unwrap();
    assert_eq!(parent.status, "resolved");
    assert_eq!(parent.resolution, context.job.original.resolution);
    assert_eq!(
        store.supervised_response(&context.job.id).unwrap().status,
        "no_change"
    );
}

#[test]
fn clarification_rounds_are_bounded_and_no_graph_change_is_binding() {
    let (_tmp, mut store, plan, mut context) = fixture();
    let mut source = context.job.original.clone();
    source.resolution.as_mut().unwrap().effects = "no_graph_change".into();
    assert!(validate_proposal(&store, &plan, &source, &replan(&plan, &context)).is_err());
    let rounds = policy(&store.root).unwrap().investigation.max_rounds;
    for round in 0..=rounds {
        deliver(&mut store, &context);
        let mut response = proposal(&context, SupervisorResponseAction::Clarify);
        response.clarification = Some(format!("Essential question {round}?"));
        store
            .complete_supervisor_response(&context.job.id, "supervisor", &response)
            .unwrap();
        let job = store.supervised_response(&context.job.id).unwrap();
        if round == rounds {
            assert_eq!(job.status, "failed");
            assert!(job.detail.contains("budget exhausted"), "{}", job.detail);
            break;
        }
        let child = store
            .decision(job.proposal_decision_id.as_deref().unwrap())
            .unwrap();
        store
            .answer_details(
                &child.id,
                child.version,
                &AnswerInput {
                    response_mode: Some(AnswerMode::Custom),
                    text: format!("Answer {round}"),
                    ..Default::default()
                },
                "Human",
                &policy(&store.root).unwrap(),
            )
            .unwrap();
        context = store
            .claim_supervisor_response("supervisor")
            .unwrap()
            .unwrap();
    }
}
