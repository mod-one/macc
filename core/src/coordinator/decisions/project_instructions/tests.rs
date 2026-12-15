use super::*;
use std::{collections::BTreeMap, path::Path};

#[path = "source_recovery_tests.rs"]
mod source_recovery_tests;

pub(super) fn fixture() -> (tempfile::TempDir, Store, Plan, Policy, Decision) {
    let (tmp, mut store, plan, _, p) = super::super::tests::fixture();
    let paths = crate::ProjectPaths::from_root(tmp.path());
    std::fs::write(tmp.path().join("second.json"), br#"{"tasks":[{"id":"A","title":"Different plan, same task id","dependencies":[]},{"id":"D","dependencies":[]}] }"#).unwrap();
    for args in [
        vec!["add", "second.json"],
        vec!["commit", "-qm", "Queue another PRD"],
    ] {
        assert!(
            crate::git::run_git_output_mapped(tmp.path(), &args, "prepare queued plan")
                .unwrap()
                .status
                .success()
        );
    }
    let mut config = crate::load_canonical_config(&paths.config_path).unwrap();
    config.automation.coordinator.as_mut().unwrap().prd_files =
        vec!["prd.json".into(), "second.json".into()];
    crate::save_canonical_config(&paths, &config).unwrap();
    let request: Request = serde_json::from_value(json!({
        "idempotency_key":"directive", "task_id":"A", "risk":"high", "kind":"decision",
        "question":"Which available environment should implementation use?",
        "investigated":["Read the environment limitations"], "recommendation":"Retain independent verification"
    })).unwrap();
    let question = store.submit(&plan, request, "worker", "agent", &p).unwrap();
    (tmp, store, plan, p, question)
}

pub(super) fn answer(store: &mut Store, p: &Policy, d: &Decision) -> Decision {
    store
        .answer_details(
            &d.id,
            d.version,
            &AnswerInput {
                instruction_scope: InstructionScope::Project,
                text:
                    "  Use current environments in this project.\nRetain deferred verification.  "
                        .into(),
                ..Default::default()
            },
            "Human",
            p,
        )
        .unwrap()
}

pub(super) fn proposal(context: &SupervisorResponseContext) -> SupervisorResponseProposal {
    SupervisorResponseProposal {
        classification: None,
        verification: None,
        acknowledgement: context.digest.clone(),
        interpretation: "Current contract already preserves required verification".into(),
        action: SupervisorResponseAction::Context,
        patch: None,
        configuration: None,
        deferred_verifications: vec![],
        clarification: None,
    }
}

pub(super) fn complete_context(store: &mut Store, context: &SupervisorResponseContext, p: &Policy) {
    store
        .record_supervisor_delivery(&context.job.id, "supervisor", "delivered-prompt")
        .unwrap();
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &proposal(context))
        .unwrap();
    let job = store
        .supervisor_responses()
        .unwrap()
        .into_iter()
        .find(|job| job.id == context.job.id)
        .unwrap();
    let child = store
        .decision(job.proposal_decision_id.as_deref().unwrap())
        .unwrap();
    if child.status != "resolved" {
        store
            .answer_details(
                &child.id,
                child.version,
                &AnswerInput {
                    response_mode: Some(AnswerMode::Structured),
                    option: Some("apply".into()),
                    text: "Apply precisely this scoped proposal".into(),
                    ..Default::default()
                },
                "Human",
                p,
            )
            .unwrap();
    }
    store.reconcile_supervisor_responses().unwrap();
}

#[test]
fn scope_is_explicit_and_legacy_answers_remain_task_scoped() {
    let input: AnswerInput =
        serde_json::from_value(json!({"text":"For all projects, continue work"})).unwrap();
    assert_eq!(input.instruction_scope, InstructionScope::Task);
    assert!(serde_json::to_value(&input)
        .unwrap()
        .get("instruction_scope")
        .is_none());
    assert!("global".parse::<InstructionScope>().is_err());
    assert_eq!(
        "project".parse::<InstructionScope>().unwrap(),
        InstructionScope::Project
    );
}

#[test]
fn all_plans_registered_now_without_activation_or_duplicate_task_jobs() {
    let (tmp, mut store, plan, p, d) = fixture();
    let before = crate::prd_queue::load(tmp.path()).unwrap();
    let answered = answer(&mut store, &p, &d);
    assert_eq!(store.plans().unwrap().len(), 2);
    let jobs = store.supervisor_responses().unwrap();
    assert_eq!(jobs.len(), 2);
    assert!(jobs.iter().all(|job| job.original == answered
        && job
            .original
            .resolution
            .as_ref()
            .unwrap()
            .text
            .starts_with("  Use")));
    assert_eq!(jobs.iter().filter(|job| job.plan_id == plan.id).count(), 1);
    assert_eq!(
        serde_json::to_value(crate::prd_queue::load(tmp.path()).unwrap()).unwrap(),
        serde_json::to_value(before).unwrap()
    );
    assert!(registry(tmp.path()).unwrap().tasks.is_empty());
    store.refresh_project_instructions().unwrap();
    assert_eq!(store.supervisor_responses().unwrap(), jobs);
    let context = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    assert!(context.payload["contracts"].as_array().unwrap().len() >= 2);
    assert!(context.payload["retained_work"].is_null());
    assert!(context.payload["project_instruction"]["original"]["resolution"]["fields"].is_null());
    store.verify().unwrap();
}

#[test]
fn partial_results_are_not_global_success_and_future_prds_inherit() {
    let (tmp, mut store, _, p, d) = fixture();
    answer(&mut store, &p, &d);
    let first = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    complete_context(&mut store, &first, &p);
    assert_eq!(store.decision(&d.id).unwrap().status, "awaiting_supervisor");
    assert_eq!(
        store
            .project_instruction_plans()
            .unwrap()
            .iter()
            .filter(|r| r.status == "no_change")
            .count(),
        1
    );
    let second = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    assert_ne!(first.job.plan_id, second.job.plan_id);
    complete_context(&mut store, &second, &p);
    assert_eq!(store.decision(&d.id).unwrap().status, "resolved");
    assert_eq!(store.project_instructions().unwrap()[0].status, "active");
    assert!(store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .is_none());
    std::fs::write(
        tmp.path().join("future.json"),
        br#"{"tasks":[{"id":"A","dependencies":[] }]}"#,
    )
    .unwrap();
    let paths = crate::ProjectPaths::from_root(tmp.path());
    let mut cfg = crate::load_canonical_config(&paths.config_path).unwrap();
    cfg.automation
        .coordinator
        .as_mut()
        .unwrap()
        .prd_files
        .push("future.json".into());
    crate::save_canonical_config(&paths, &cfg).unwrap();
    let future = store
        .ensure_plan(
            tmp.path(),
            Path::new("future.json"),
            "main",
            &Default::default(),
        )
        .unwrap();
    let context = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    assert_eq!(context.job.plan_id, future.id);
    assert_eq!(context.payload["contracts"].as_array().unwrap().len(), 1);
    assert_eq!(context.job.original.id, d.id);
}

#[test]
fn revocation_and_new_answer_versions_invalidate_pending_proposals() {
    let (_tmp, mut store, _, p, d) = fixture();
    let answered = answer(&mut store, &p, &d);
    let context = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    store
        .record_supervisor_delivery(&context.job.id, "supervisor", "delivered")
        .unwrap();
    store
        .revoke(&d.id, answered.version, "Human", "No longer applicable")
        .unwrap();
    assert!(store
        .complete_supervisor_response(&context.job.id, "supervisor", &proposal(&context))
        .is_err());
    assert!(store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .is_none());
    assert_eq!(store.project_instructions().unwrap()[0].status, "revoked");
    assert!(store
        .project_instruction_plans()
        .unwrap()
        .iter()
        .all(|r| r.status == "error"));
}

#[test]
fn signed_challenge_binds_scope_and_structured_answers_cannot_expand_it() {
    let (_tmp, mut store, _, p, d) = fixture();
    let mut input = AnswerInput {
        text: "Apply to all projects".into(),
        ..Default::default()
    };
    let task = answer_challenge(&d, &input, &p);
    input.instruction_scope = InstructionScope::Project;
    assert_ne!(task, answer_challenge(&d, &input, &p));
    input.response_mode = Some(AnswerMode::Structured);
    assert!(store
        .answer_details(&d.id, d.version, &input, "Human", &p)
        .is_err());
    assert!(store.project_instructions().unwrap().is_empty());
}

#[test]
fn native_replan_remains_plan_scoped_for_colliding_task_ids() {
    let (_tmp, mut store, original, p, d) = fixture();
    answer(&mut store, &p, &d);
    let first = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    complete_context(&mut store, &first, &p);
    let context = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    let plan = store.plan(&context.job.plan_id).unwrap();
    assert_ne!(plan.id, original.id);
    let mut change = proposal(&context);
    change.action = SupervisorResponseAction::Replan;
    change.patch = Some(Patch {
        plan_id: plan.id.clone(),
        base_graph_version: plan.graph_version,
        idempotency_key: context.job.id.clone(),
        reason: "Record current environment without claiming successful checks".into(),
        decision_refs: vec![],
        metadata_changes: BTreeMap::new(),
        operations: vec![Operation::UpdateTask {
            task_id: "A".into(),
            changes: BTreeMap::from([("notes".into(), json!("Keep unavailable tests pending"))]),
        }],
    });
    store
        .record_supervisor_delivery(&context.job.id, "supervisor", "delivered-prompt")
        .unwrap();
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &change)
        .unwrap();
    let job = store
        .supervisor_responses()
        .unwrap()
        .into_iter()
        .find(|j| j.id == context.job.id)
        .unwrap();
    assert_eq!(job.status, "awaiting_approval", "{}", job.detail);
    let child = store
        .decision(job.proposal_decision_id.as_deref().unwrap())
        .unwrap();
    assert_eq!(child.plan_id, plan.id);
    assert_eq!(child.request.scope, "task");
    assert_eq!(
        crate::prd_queue::answer_plan(&store.root, &child.id)
            .unwrap()
            .1
            .id,
        plan.id
    );
    assert!(poll_snapshot(&store.root).unwrap()["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["id"] == child.id));
    assert!(!store
        .applicable_decisions(&original)
        .unwrap()
        .iter()
        .any(|d| d.id == child.id));
    assert_eq!(
        store.plan(&original.id).unwrap().graph["tasks"][0]["notes"],
        Value::Null
    );
    assert_eq!(store.plan(&plan.id).unwrap().graph_version, 1);
    store
        .answer_details(
            &child.id,
            child.version,
            &AnswerInput {
                response_mode: Some(AnswerMode::Structured),
                text: "Apply exactly this plan's patch".into(),
                option: Some("apply".into()),
                apply_patch: true,
                ..Default::default()
            },
            "Human",
            &p,
        )
        .unwrap();
    assert_eq!(
        store.plan(&plan.id).unwrap().graph["tasks"][0]["notes"],
        "Keep unavailable tests pending"
    );
    assert_eq!(
        store.plan(&original.id).unwrap().graph["tasks"][0]["notes"],
        Value::Null
    );
}

#[test]
fn retained_blocker_is_not_project_wide_success() {
    let (_tmp, mut store, _, p, d) = fixture();
    answer(&mut store, &p, &d);
    let blocked = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    store
        .record_supervisor_delivery(&blocked.job.id, "supervisor", "delivered-prompt")
        .unwrap();
    let mut response = proposal(&blocked);
    response.action = SupervisorResponseAction::KeepBlocked;
    response.interpretation =
        "Cannot safely revise this requirement; missing environmental evidence remains necessary"
            .into();
    store
        .complete_supervisor_response(&blocked.job.id, "supervisor", &response)
        .unwrap();
    let other = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    complete_context(&mut store, &other, &p);
    assert_eq!(store.decision(&d.id).unwrap().status, "awaiting_supervisor");
    let plans = store.project_instruction_plans().unwrap();
    assert_eq!(plans.iter().filter(|p| p.status == "error").count(), 1);
    assert_eq!(plans.iter().filter(|p| p.status == "no_change").count(), 1);
    assert!(plans
        .iter()
        .find(|p| p.status == "error")
        .unwrap()
        .detail
        .contains("retained a blocker"));
    assert!(store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .is_none());
}
