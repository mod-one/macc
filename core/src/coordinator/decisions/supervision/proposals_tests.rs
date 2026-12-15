use super::*;

fn fixture() -> (tempfile::TempDir, Store, Plan, SupervisorResponseContext) {
    let (tmp, mut store, plan, _, policy) = super::super::super::tests::fixture();
    let request: Request = serde_json::from_value(json!({
        "idempotency_key":"instruction", "task_id":"A", "risk":"high",
        "question":"Which implementation should be retained?", "investigated":["Read the contract"],
        "recommendation":"Keep the current implementation until reviewed"
    }))
    .unwrap();
    let question = store
        .submit(&plan, request, "worker", "agent", &policy)
        .unwrap();
    store.answer_details(&question.id, question.version, &AnswerInput {
        response_mode: Some(AnswerMode::Custom), text:"Use the existing environment. Keep all future verification obligations.\nDo not claim they passed.".into(),
        ..Default::default()
    }, "Human", &policy).unwrap();
    let context = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    (tmp, store, plan, context)
}

fn proposal(
    context: &SupervisorResponseContext,
    action: SupervisorResponseAction,
) -> SupervisorResponseProposal {
    SupervisorResponseProposal {
        classification: None,
        verification: None,
        acknowledgement: context.digest.clone(),
        interpretation:
            "Preserve the user's exact instruction and revise only the implementation notes".into(),
        action,
        patch: None,
        configuration: None,
        deferred_verifications: vec![],
        clarification: None,
    }
}

fn replan(plan: &Plan, context: &SupervisorResponseContext) -> SupervisorResponseProposal {
    let mut result = proposal(context, SupervisorResponseAction::Replan);
    result.patch = Some(Patch {
        plan_id: plan.id.clone(),
        base_graph_version: plan.graph_version,
        idempotency_key: format!("response-{}", context.job.id),
        reason: result.interpretation.clone(),
        decision_refs: vec![],
        metadata_changes: BTreeMap::new(),
        operations: vec![Operation::UpdateTask {
            task_id: "A".into(),
            changes: BTreeMap::from([(
                "notes".into(),
                json!("Use the current development environment; verification remains required"),
            )]),
        }],
    });
    result
}

fn deliver(store: &mut Store, context: &SupervisorResponseContext) {
    store
        .record_supervisor_delivery(&context.job.id, "supervisor", "exact-prompt-digest")
        .unwrap();
}

fn approve(store: &mut Store, context: &SupervisorResponseContext, apply_patch: bool) -> Decision {
    let job = store.supervised_response(&context.job.id).unwrap();
    let child = store
        .decision(job.proposal_decision_id.as_deref().unwrap())
        .unwrap();
    store
        .answer_details(
            &child.id,
            child.version,
            &AnswerInput {
                response_mode: Some(AnswerMode::Structured),
                option: Some("apply".into()),
                text: "Apply precisely this preview".into(),
                apply_patch,
                ..Default::default()
            },
            "Human",
            &policy(&store.root).unwrap(),
        )
        .unwrap()
}

#[path = "proposals_tests/authority.rs"]
mod authority;
#[path = "proposals_tests/effects.rs"]
mod effects;
#[path = "proposals_tests/external_deferrals.rs"]
mod external_deferrals;
#[path = "proposals_tests/governance.rs"]
mod governance;
#[path = "proposals_tests/lifecycle.rs"]
mod lifecycle;
