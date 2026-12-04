//! Project scope must preserve approval policy and native clarification authority.
use super::tests::{answer, complete_context, fixture, proposal};
use super::*;

#[test]
fn aggregate_completion_replays_and_removed_source_only_grants_revocation() {
    let (tmp, mut store, original, p, d) = fixture();
    answer(&mut store, &p, &d);
    for _ in 0..2 {
        let context = store
            .claim_supervisor_response("supervisor")
            .unwrap()
            .unwrap();
        complete_context(&mut store, &context, &p);
    }
    store.verify().unwrap();
    drop(store);
    let store = Store::open(tmp.path()).unwrap();
    assert_eq!(store.decision(&d.id).unwrap().status, "resolved");
    let paths = crate::ProjectPaths::from_root(tmp.path());
    let mut cfg = crate::load_canonical_config(&paths.config_path).unwrap();
    cfg.automation.coordinator.as_mut().unwrap().prd_files = vec!["second.json".into()];
    crate::save_canonical_config(&paths, &cfg).unwrap();
    std::fs::remove_file(tmp.path().join("prd.json")).unwrap();
    assert!(crate::prd_queue::answer_plan(tmp.path(), &d.id).is_err());
    let (mut owner, plan) = crate::prd_queue::revocation_plan(tmp.path(), &d.id).unwrap();
    assert_eq!(plan.id, original.id);
    let active = owner
        .plans()
        .unwrap()
        .into_iter()
        .find(|p| p.source == "second.json")
        .unwrap();
    let current = owner.decision(&d.id).unwrap();
    let revoke = OperatorIntent::Revoke {
        id: d.id.clone(),
        version: current.version,
        reason: "Withdraw directive after queue removal".into(),
    };
    owner.operator_in_scope(&active, &revoke).unwrap();
    assert!(owner
        .operator_in_scope(
            &active,
            &OperatorIntent::Answer {
                id: d.id.clone(),
                version: current.version,
                input: AnswerInput {
                    text: "Do not broaden ordinary actions".into(),
                    ..Default::default()
                }
            }
        )
        .is_err());
    owner
        .revoke(
            &d.id,
            current.version,
            "Human",
            "Withdraw directive after queue removal",
        )
        .unwrap();
    owner.verify().unwrap();
    assert_eq!(owner.project_instructions().unwrap()[0].status, "revoked");
}

#[test]
fn originating_plan_context_is_ready_without_resolving_other_plan_blockers() {
    let (_tmp, mut store, original, p, d) = fixture();
    answer(&mut store, &p, &d);
    let first = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    assert_eq!(first.job.plan_id, original.id);
    complete_context(&mut store, &first, &p);
    let current = store.decision(&d.id).unwrap();
    let plan = store.plan(&original.id).unwrap();
    assert_eq!(current.status, "awaiting_supervisor");
    assert!(store
        .project_instruction_reconciled_for_plan(&current, &plan)
        .unwrap());
    let context = store
        .context(&plan, "A", "next-attempt", "dev", &p)
        .unwrap();
    assert!(context
        .bindings
        .iter()
        .any(|binding| binding.id == d.id && binding.status == "awaiting_supervisor"));
    let other = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    let mut kept = proposal(&other);
    kept.action = SupervisorResponseAction::KeepBlocked;
    deliver(&mut store, &other, &kept);
    assert_eq!(store.decision(&d.id).unwrap().status, "awaiting_supervisor");
    assert!(store
        .project_instruction_reconciled_for_plan(&current, &plan)
        .unwrap());
    assert!(!store
        .project_instruction_reconciled_for_plan(&current, &store.plan(&other.job.plan_id).unwrap())
        .unwrap());
    store.verify().unwrap();
}

#[test]
fn protected_project_request_cannot_be_resolved_by_aggregate_on_restart() {
    for kind in ["approval", "authorization"] {
        let (tmp, mut store, plan, p, _) = fixture();
        let request: Request = serde_json::from_value(json!({
            "idempotency_key":kind, "task_id":"A", "kind":kind,
            "operation_id":"protected-fixture-operation",
            "risk":"critical", "question":"Authorize this specific operation?",
            "investigated":["Inspected the operation"], "recommendation":"Require explicit approval"
        }))
        .unwrap();
        let d = store.submit(&plan, request, "worker", "agent", &p).unwrap();
        answer(&mut store, &p, &d);
        let first = store
            .claim_supervisor_response("supervisor")
            .unwrap()
            .unwrap();
        assert_eq!(first.job.plan_id, plan.id);
        let mut kept = proposal(&first);
        kept.action = SupervisorResponseAction::KeepBlocked;
        deliver(&mut store, &first, &kept);
        let other = store
            .claim_supervisor_response("supervisor")
            .unwrap()
            .unwrap();
        complete_context(&mut store, &other, &p);
        assert_eq!(store.decision(&d.id).unwrap().status, "awaiting_supervisor");
        let failed = response(&store, &other.job.id);
        assert_eq!(failed.status, "failed", "{}", failed.detail);
        assert!(failed
            .detail
            .contains("cannot resolve approval or authorization"));
        drop(store);
        let mut store = Store::open(tmp.path()).unwrap();
        store.refresh_project_instructions().unwrap();
        store.finish_project_instruction_if_ready(&d.id).unwrap();
        assert_eq!(store.decision(&d.id).unwrap().status, "awaiting_supervisor");
    }
}

pub(super) fn response(store: &Store, id: &str) -> SupervisedResponse {
    store
        .supervisor_responses()
        .unwrap()
        .into_iter()
        .find(|job| job.id == id)
        .unwrap()
}

pub(super) fn deliver(
    store: &mut Store,
    context: &SupervisorResponseContext,
    proposed: &SupervisorResponseProposal,
) {
    store
        .record_supervisor_delivery(&context.job.id, "supervisor", "exact-delivered-prompt")
        .unwrap();
    store
        .complete_supervisor_response(&context.job.id, "supervisor", proposed)
        .unwrap();
}

pub(super) fn replan(
    store: &Store,
    context: &SupervisorResponseContext,
) -> SupervisorResponseProposal {
    let plan = store.plan(&context.job.plan_id).unwrap();
    let mut proposed = proposal(context);
    proposed.action = SupervisorResponseAction::Replan;
    proposed.patch = Some(Patch {
        plan_id: plan.id.clone(),
        base_graph_version: plan.graph_version,
        idempotency_key: context.job.id.clone(),
        reason: "Record the reviewed instruction without claiming verification".into(),
        decision_refs: vec![],
        metadata_changes: Default::default(),
        operations: vec![Operation::UpdateTask {
            task_id: "A".into(),
            changes: std::collections::BTreeMap::from([(
                "notes".into(),
                json!("Use current environment; verification remains required"),
            )]),
        }],
    });
    proposed
}

pub(super) fn approve(store: &mut Store, job_id: &str, p: &Policy) {
    let job = response(store, job_id);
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
                text: "Apply precisely the reviewed effects".into(),
                apply_patch: job.proposal.as_ref().unwrap().patch.is_some(),
                ..Default::default()
            },
            "Human",
            p,
        )
        .unwrap();
    store.reconcile_supervisor_responses().unwrap();
}

#[test]
fn project_consequences_preserve_requirement_path_and_task_mandatory_rules() {
    for selector in ["requirement", "path", "task"] {
        for changes in [false, true] {
            let (tmp, mut store, plan, mut p, _) = fixture();
            p.human_question_min_risk = Consultation::Critical;
            let mut rule = GovernanceRule {
                id: "original-constraint".into(),
                minimum_risk: Risk::High,
                mandatory_human: true,
                ..Default::default()
            };
            match selector {
                "requirement" => rule.requirement_refs = vec!["R-WINDOWS".into()],
                "path" => rule.affected_paths = vec!["src/original".into()],
                _ => rule.task_prefixes = vec!["C".into()],
            }
            p.governance_rules.push(rule);
            let paths = crate::ProjectPaths::from_root(tmp.path());
            let mut config = crate::load_canonical_config(&paths.config_path).unwrap();
            config.automation.coordinator.as_mut().unwrap().decisions = Some(p.clone());
            crate::save_canonical_config(&paths, &config).unwrap();
            let request: Request = serde_json::from_value(json!({
                "idempotency_key":"governed-project", "task_id":"C", "risk":"high", "kind":"decision",
                "requirement_refs":["R-WINDOWS"], "affected_paths":["src/original"],
                "question":"Which available environment should implementation use?",
                "investigated":["Read the original environmental requirement"], "recommendation":"Retain verification"
            })).unwrap();
            let d = store.submit(&plan, request, "worker", "agent", &p).unwrap();
            assert_eq!(d.status, "pending_human");
            answer(&mut store, &p, &d);
            for _ in 0..2 {
                let context = store
                    .claim_supervisor_response("supervisor")
                    .unwrap()
                    .unwrap();
                let proposed = if changes {
                    replan(&store, &context)
                } else {
                    proposal(&context)
                };
                deliver(&mut store, &context, &proposed);
                let job = response(&store, &context.job.id);
                assert_eq!(
                    job.status, "awaiting_approval",
                    "{selector}/{changes}: {}",
                    job.detail
                );
                let child = store
                    .decision(job.proposal_decision_id.as_deref().unwrap())
                    .unwrap();
                assert_eq!(child.status, "pending_human", "{selector}/{changes}");
                assert!(child.policy_reason.contains("Mandatory"));
                assert_eq!(child.request.scope, "task");
                assert!(
                    child.request.affected_paths.is_empty(),
                    "Inherited governance is not an effect path restriction"
                );
                assert_eq!(store.plan(&context.job.plan_id).unwrap().graph_version, 1);
                approve(&mut store, &job.id, &p);
            }
        }
    }
}
