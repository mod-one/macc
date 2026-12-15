use super::*;

fn assert_unobserved_instruction(fixture: &Fixture) {
    let snapshot = fixture.storage().load_snapshot().unwrap();
    let task = snapshot.registry.find_task("A").unwrap();
    assert_eq!(task.state, "blocked");
    assert_eq!(task.task_runtime.last_error_code.as_deref(), Some("E904"));
    assert_eq!(
        task.task_runtime.claim_id.as_deref(),
        Some("retained-invocation")
    );
    assert_eq!(task.task_runtime.current_phase.as_deref(), Some("fix"));
    assert!(!task.task_runtime.extra.contains_key("decision_wait"));
    assert!(!task
        .task_runtime
        .last_error_message
        .as_deref()
        .unwrap()
        .contains("DM_STALE"));
}

#[test]
fn replaced_custom_instruction_resumes_retained_fix_without_observing_the_wait() {
    let mut fixture = Fixture::prepared(true);
    let original = fixture.response.clone();
    assert_unobserved_instruction(&fixture);
    let decision = fixture.store.decision(&original.job.decision_id).unwrap();
    let exact = "Use the existing environment instead; preserve retained corrections and keep supported-environment validation outstanding.";
    fixture
        .store
        .answer_details(
            &decision.id,
            decision.version,
            &dm::AnswerInput {
                response_mode: Some(dm::AnswerMode::Custom),
                text: exact.into(),
                ..Default::default()
            },
            "Human",
            &dm::policy(fixture.root.path()).unwrap(),
        )
        .unwrap();
    fixture.claim_response();
    assert_ne!(fixture.response.job.id, original.job.id);
    assert_eq!(fixture.response.job.decision_id, original.job.decision_id);
    assert!(fixture.response.job.answer_version > original.job.answer_version);
    assert_eq!(
        fixture
            .response
            .job
            .original
            .resolution
            .as_ref()
            .unwrap()
            .text,
        exact
    );
    let retired = fixture
        .store
        .supervisor_responses()
        .unwrap()
        .into_iter()
        .find(|job| job.id == original.job.id)
        .unwrap();
    assert_eq!(retired.status, "superseded");
    assert_eq!(
        retired.original.resolution,
        original.job.original.resolution
    );
    fixture.propose_replan();
    fixture.approve();
    assert_unobserved_instruction(&fixture);
    assert_applied_retained_fix_resumes(fixture);
}

#[test]
fn clarified_custom_instruction_resumes_retained_fix_after_parent_reconciliation() {
    let mut fixture = Fixture::prepared(true);
    let original = fixture.response.clone();
    assert_unobserved_instruction(&fixture);
    fixture.store.complete_supervisor_response(
        &original.job.id,
        "supervisor",
        &dm::SupervisorResponseProposal {
            classification: None, verification: None,
            acknowledgement: original.digest.clone(),
            interpretation: "Clarify the implementation environment without claiming successful verification".into(),
            action: dm::SupervisorResponseAction::Clarify,
            patch: None,
            configuration: None,
            deferred_verifications: vec![],
            clarification: Some("Which existing environment should the retained correction target?".into()),
        },
    ).unwrap();
    let parent_job = fixture
        .store
        .supervisor_responses()
        .unwrap()
        .into_iter()
        .find(|job| job.id == original.job.id)
        .unwrap();
    let clarification = fixture
        .store
        .decision(parent_job.proposal_decision_id.as_deref().unwrap())
        .unwrap();
    let exact = "Use the current Linux environment. Keep the retained correction and leave supported Windows verification outstanding.";
    fixture
        .store
        .answer_details(
            &clarification.id,
            clarification.version,
            &dm::AnswerInput {
                response_mode: Some(dm::AnswerMode::Custom),
                text: exact.into(),
                ..Default::default()
            },
            "Human",
            &dm::policy(fixture.root.path()).unwrap(),
        )
        .unwrap();
    fixture.store.reconcile_supervisor_responses().unwrap();
    assert_eq!(
        fixture
            .store
            .decision(&original.job.decision_id)
            .unwrap()
            .status,
        "awaiting_supervisor"
    );
    fixture.claim_response();
    assert_eq!(fixture.response.job.decision_id, clarification.id);
    assert_eq!(
        fixture
            .response
            .job
            .original
            .resolution
            .as_ref()
            .unwrap()
            .text,
        exact
    );
    let context: Value =
        serde_json::from_str(&fixture.response.job.original.request.context).unwrap();
    assert_eq!(
        context["original_response"]["text"],
        original.job.original.resolution.as_ref().unwrap().text
    );
    fixture.propose_replan();
    fixture.approve();
    fixture.store.reconcile_supervisor_responses().unwrap();
    fixture.store.reconcile_supervisor_responses().unwrap();
    let parent = fixture.store.decision(&original.job.decision_id).unwrap();
    assert_eq!(parent.status, "resolved");
    assert_eq!(parent.resolution, original.job.original.resolution);
    let parent_job = fixture
        .store
        .supervisor_responses()
        .unwrap()
        .into_iter()
        .find(|job| job.id == original.job.id)
        .unwrap();
    assert_eq!(parent_job.status, "applied", "{}", parent_job.detail);
    assert_unobserved_instruction(&fixture);
    assert_applied_retained_fix_resumes(fixture);
}
