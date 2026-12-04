use super::*;

#[test]
fn restored_empty_plan_clears_its_error_without_creating_a_response_job() {
    let (tmp, mut store, _, p, decision) = fixture();
    let source = tmp.path().join("second.json");
    let bytes = br#"{"tasks":[]}"#;
    std::fs::write(&source, bytes).unwrap();
    answer(&mut store, &p, &decision);
    let context = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    std::fs::write(&source, "invalid JSON").unwrap();
    store.refresh_project_instructions().unwrap();
    complete_context(&mut store, &context, &p);
    assert_eq!(
        store.decision(&decision.id).unwrap().status,
        "awaiting_supervisor"
    );
    std::fs::write(&source, bytes).unwrap();
    store.refresh_project_instructions().unwrap();
    assert_eq!(store.decision(&decision.id).unwrap().status, "resolved");
    assert_eq!(store.supervisor_responses().unwrap().len(), 1);
    let empty = store
        .project_instruction_plans()
        .unwrap()
        .into_iter()
        .find(|r| r.source == "second.json")
        .unwrap();
    assert_eq!(empty.status, "no_change");
    assert!(empty.source_error.is_none());
    assert!(empty.response_id.is_none());
}

#[test]
fn restored_source_recovers_the_existing_job_and_aggregate_without_more_model_work() {
    let (tmp, mut store, _, p, decision) = fixture();
    answer(&mut store, &p, &decision);
    for _ in 0..2 {
        let context = store
            .claim_supervisor_response("supervisor")
            .unwrap()
            .unwrap();
        complete_context(&mut store, &context, &p);
    }
    let jobs = store.supervisor_responses().unwrap();
    let before = store.project_instruction_plans().unwrap();
    let source = tmp.path().join("second.json");
    let bytes = std::fs::read(&source).unwrap();
    std::fs::write(&source, "{ incomplete external edit").unwrap();
    store.refresh_project_instructions().unwrap();
    let broken = store
        .project_instruction_plans()
        .unwrap()
        .into_iter()
        .find(|r| r.source == "second.json")
        .unwrap();
    assert_eq!(broken.status, "error");
    assert!(broken.source_error.is_some());
    assert_eq!(
        broken.response_id,
        before
            .iter()
            .find(|r| r.source == "second.json")
            .unwrap()
            .response_id
    );
    std::fs::write(&source, &bytes).unwrap();
    store.refresh_project_instructions().unwrap();
    assert_eq!(store.supervisor_responses().unwrap(), jobs);
    assert!(store
        .project_instruction_plans()
        .unwrap()
        .iter()
        .all(|r| r.status == "no_change" && r.source_error.is_none()));
    assert!(store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .is_none());
    assert_eq!(store.decision(&decision.id).unwrap().status, "resolved");
}

#[test]
fn legacy_error_row_relinks_a_pending_response_without_spending_another_attempt() {
    let (tmp, mut store, _, p, decision) = fixture();
    answer(&mut store, &p, &decision);
    let mut broken = store
        .project_instruction_plans()
        .unwrap()
        .into_iter()
        .find(|r| r.source == "second.json")
        .unwrap();
    let existing = broken.response_id.clone();
    broken.plan_id = None;
    broken.response_id = None;
    broken.graph_digest.clear();
    broken.status = "error".into();
    broken.detail = "Historical transient source failure".into();
    store.save_instruction_plan(&broken).unwrap();
    store.refresh_project_instructions().unwrap();
    let restored = store
        .project_instruction_plans()
        .unwrap()
        .into_iter()
        .find(|r| r.source == "second.json")
        .unwrap();
    assert_eq!(restored.response_id, existing);
    assert_eq!(restored.status, "pending");
    assert_eq!(store.supervisor_responses().unwrap().len(), 2);
    for _ in 0..2 {
        let context = store
            .claim_supervisor_response("supervisor")
            .unwrap()
            .unwrap();
        complete_context(&mut store, &context, &p);
    }
    assert_eq!(store.decision(&decision.id).unwrap().status, "resolved");
    assert_eq!(crate::prd_queue::load(tmp.path()).unwrap().next, 0);
}
