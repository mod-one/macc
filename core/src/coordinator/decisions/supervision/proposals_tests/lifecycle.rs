use super::*;

#[test]
fn completion_requires_owned_delivered_exact_context_ack() {
    let (_tmp, mut store, _plan, context) = fixture();
    let mut response = proposal(&context, SupervisorResponseAction::KeepBlocked);
    assert!(store
        .complete_supervisor_response(&context.job.id, "supervisor", &response)
        .is_err());
    deliver(&mut store, &context);
    assert!(store
        .complete_supervisor_response(&context.job.id, "other-owner", &response)
        .is_err());
    response.acknowledgement.push_str("stale");
    assert!(store
        .complete_supervisor_response(&context.job.id, "supervisor", &response)
        .is_err());
    assert!(store
        .supervised_response(&context.job.id)
        .unwrap()
        .acknowledged_at
        .is_none());
}

#[test]
fn keep_blocked_preserves_exact_response_without_evidence_or_success() {
    let (_tmp, mut store, _plan, context) = fixture();
    deliver(&mut store, &context);
    store
        .complete_supervisor_response(
            &context.job.id,
            "supervisor",
            &proposal(&context, SupervisorResponseAction::KeepBlocked),
        )
        .unwrap();
    let source = store.decision(&context.job.decision_id).unwrap();
    assert_eq!(source.status, "blocked_external");
    assert_eq!(source.resolution, context.job.original.resolution);
    let job = store.supervised_response(&context.job.id).unwrap();
    assert_eq!(job.status, "no_change");
    assert!(job.acknowledged_at.is_some());
    assert!(job.applied_at.is_none());
    store.reconcile_supervisor_responses().unwrap();
    assert_eq!(source, store.decision(&source.id).unwrap());
}

#[test]
fn invalid_proposal_retains_diagnosis_and_parent_waits() {
    let (_tmp, mut store, _plan, context) = fixture();
    deliver(&mut store, &context);
    let response = proposal(&context, SupervisorResponseAction::Replan);
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &response)
        .unwrap();
    let job = store.supervised_response(&context.job.id).unwrap();
    assert_eq!(job.status, "failed");
    assert_eq!(job.interpretation, response.interpretation);
    assert!(job.acknowledged_at.is_some());
    assert_eq!(
        store.decision(&context.job.decision_id).unwrap().status,
        "awaiting_supervisor"
    );
}

#[test]
fn native_replan_waits_for_explicit_exact_patch_approval_and_projection() {
    let (tmp, mut store, plan, context) = fixture();
    deliver(&mut store, &context);
    let response = replan(&plan, &context);
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &response)
        .unwrap();
    let job = store.supervised_response(&context.job.id).unwrap();
    assert_eq!(job.status, "awaiting_approval", "{}", job.detail);
    let child = store
        .decision(job.proposal_decision_id.as_ref().unwrap())
        .unwrap();
    assert_eq!(child.status, "pending_human");
    assert_eq!(child.requester_origin, "supervisor_reconciliation");
    assert_eq!(child.request.options[0].proposed_patch, response.patch);
    assert_eq!(
        store.plan(&plan.id).unwrap().graph_version,
        plan.graph_version
    );
    approve(&mut store, &context, true);
    assert_eq!(
        store.decision(&context.job.decision_id).unwrap().status,
        "awaiting_supervisor"
    );
    drop(store);
    let mut store = Store::open(tmp.path()).unwrap();
    store.reconcile_supervisor_responses().unwrap();
    let job = store.supervised_response(&context.job.id).unwrap();
    assert_eq!(job.status, "applied", "{}", job.detail);
    assert!(job.applied_at.is_some());
    let source = store.decision(&job.decision_id).unwrap();
    assert_eq!(source.status, "resolved");
    assert_eq!(source.resolution, context.job.original.resolution);
    let plan = store.plan(&plan.id).unwrap();
    assert_eq!(plan.graph_version, plan.projected_version);
    assert_eq!(
        store.projection_diff(tmp.path(), &plan).unwrap()["changed"],
        false
    );
    store.reconcile_supervisor_responses().unwrap();
    assert_eq!(source.version, store.decision(&source.id).unwrap().version);
    let applications: Vec<_> = store
        .events(&plan.id)
        .unwrap()
        .into_iter()
        .filter(|event| event["kind"] == "supervisor.application")
        .collect();
    assert_eq!(
        applications.len(),
        1,
        "restart must not duplicate preparation"
    );
    let payload = &applications[0]["payload"];
    assert_eq!(payload["id"], job.id);
    assert_eq!(payload["plan_id"], plan.id);
    let stored: String = store
        .db
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [format!("supervisor-application:{}", job.id)],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        payload["receipt"],
        serde_json::from_str::<Value>(&stored).unwrap()
    );
}

#[test]
fn selecting_apply_without_patch_consent_cannot_complete_source() {
    let (_tmp, mut store, plan, context) = fixture();
    deliver(&mut store, &context);
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &replan(&plan, &context))
        .unwrap();
    approve(&mut store, &context, false);
    store.reconcile_supervisor_responses().unwrap();
    assert_eq!(
        store.supervised_response(&context.job.id).unwrap().status,
        "awaiting_approval"
    );
    assert_eq!(
        store.plan(&plan.id).unwrap().graph_version,
        plan.graph_version
    );
    assert_eq!(
        store.decision(&context.job.decision_id).unwrap().status,
        "awaiting_supervisor"
    );
}

#[test]
fn source_or_policy_revision_cannot_reuse_old_effect_authority() {
    let (tmp, mut store, plan, context) = fixture();
    deliver(&mut store, &context);
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &replan(&plan, &context))
        .unwrap();
    let paths = crate::ProjectPaths::from_root(tmp.path());
    transaction::update(&paths, None, |cfg| {
        cfg.automation
            .coordinator
            .as_mut()
            .unwrap()
            .decisions
            .as_mut()
            .unwrap()
            .human_question_min_risk = Consultation::Low;
        Ok(())
    })
    .unwrap();
    store.reconcile_supervisor_responses().unwrap();
    assert_eq!(
        store.supervised_response(&context.job.id).unwrap().status,
        "superseded"
    );
    assert_eq!(
        store.plan(&plan.id).unwrap().graph_version,
        plan.graph_version
    );
}

#[test]
fn clarification_never_auto_resolves_an_unknown_fact() {
    let (_tmp, mut store, _plan, context) = fixture();
    deliver(&mut store, &context);
    let mut response = proposal(&context, SupervisorResponseAction::Clarify);
    response.clarification = Some("Which verification must remain mandatory?".into());
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &response)
        .unwrap();
    let job = store.supervised_response(&context.job.id).unwrap();
    assert_eq!(job.status, "awaiting_approval", "{}", job.detail);
    let child = store
        .decision(job.proposal_decision_id.as_deref().unwrap())
        .unwrap();
    assert_eq!(child.status, "pending_human");
    assert_eq!(child.request.kind, "clarification");
    assert!(child.resolution.is_none());
    assert_eq!(
        store.decision(&context.job.decision_id).unwrap().status,
        "awaiting_supervisor"
    );
}

#[test]
fn context_is_not_evidence_or_sensitive_approval() {
    let (_tmp, store, plan, context) = fixture();
    let response = proposal(&context, SupervisorResponseAction::Context);
    for kind in ["intervention", "approval", "authorization"] {
        let mut source = context.job.original.clone();
        source.request.kind = kind.into();
        assert!(
            validate_proposal(&store, &plan, &source, &response).is_err(),
            "{kind}"
        );
        if kind != "intervention" {
            assert!(
                validate_proposal(&store, &plan, &source, &replan(&plan, &context)).is_err(),
                "{kind} replan"
            );
        }
    }
}
