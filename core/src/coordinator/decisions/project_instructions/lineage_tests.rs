use super::audit_regressions::{approve, deliver, replan, response};
use super::tests::{answer, complete_context, fixture, proposal};
use super::*;

fn followup(
    action: SupervisorResponseAction,
) -> (
    tempfile::TempDir,
    Store,
    Policy,
    Decision,
    SupervisorResponseContext,
) {
    let (tmp, mut store, original, p, d) = fixture();
    answer(&mut store, &p, &d);
    let first = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    complete_context(&mut store, &first, &p);
    let future = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    assert_ne!(future.job.plan_id, original.id);
    assert!(registry_for_plan(tmp.path(), &store.plan(&future.job.plan_id).unwrap()).is_err());
    let mut proposed = proposal(&future);
    proposed.action = action;
    if action == SupervisorResponseAction::Clarify {
        proposed.clarification = Some("Which checks must remain required?".into());
    }
    deliver(&mut store, &future, &proposed);
    let job = response(&store, &future.job.id);
    let child = store
        .decision(job.proposal_decision_id.as_deref().unwrap())
        .unwrap();
    assert!(store.is_project_instruction_decision(&child.id).unwrap());
    store
        .answer_details(
            &child.id,
            child.version,
            &AnswerInput {
                text: "  Keep all checks pending. Use available environments for implementation.  "
                    .into(),
                ..Default::default()
            },
            "Human",
            &p,
        )
        .unwrap();
    store.reconcile_supervisor_responses().unwrap();
    let next = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    assert_eq!(next.job.decision_id, child.id);
    assert_eq!(next.job.plan_id, future.job.plan_id);
    assert_eq!(next.payload["instruction_scope"], "project");
    assert_eq!(
        next.job
            .original
            .resolution
            .as_ref()
            .unwrap()
            .instruction_scope,
        InstructionScope::Task
    );
    (tmp, store, p, d, next)
}

#[test]
fn future_plan_clarification_and_alternative_reply_reach_native_public_approval() {
    for action in [
        SupervisorResponseAction::Clarify,
        SupervisorResponseAction::Context,
    ] {
        let (tmp, mut store, p, original, next) = followup(action);
        let queue_before =
            serde_json::to_value(crate::prd_queue::load(tmp.path()).unwrap()).unwrap();
        let proposed = replan(&store, &next);
        deliver(&mut store, &next, &proposed);
        let job = response(&store, &next.job.id);
        assert_eq!(job.status, "awaiting_approval", "{}", job.detail);
        let child = store
            .decision(job.proposal_decision_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(child.status, "pending_human");
        assert!(store.is_project_instruction_decision(&child.id).unwrap());
        assert_eq!(
            crate::prd_queue::answer_plan(tmp.path(), &child.id)
                .unwrap()
                .1
                .id,
            next.job.plan_id
        );
        assert!(poll_snapshot(tmp.path()).unwrap()["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["id"] == child.id));
        approve(&mut store, &job.id, &p);
        store.reconcile_supervisor_responses().unwrap();
        assert_eq!(response(&store, &job.id).status, "applied");
        assert_eq!(store.decision(&original.id).unwrap().status, "resolved");
        assert_eq!(
            store.plan(&job.plan_id).unwrap().graph["tasks"][0]["notes"],
            "Use current environment; verification remains required"
        );
        assert_eq!(
            serde_json::to_value(crate::prd_queue::load(tmp.path()).unwrap()).unwrap(),
            queue_before
        );
        store.verify().unwrap();
        drop(store);
        Store::open(tmp.path()).unwrap().verify().unwrap();
    }
}

#[test]
fn project_descendant_rejects_revocation_foreign_plan_and_cycles() {
    let (_tmp, mut store, _p, original, next) = followup(SupervisorResponseAction::Clarify);
    assert!(store
        .project_instruction_ancestry(&next.job)
        .unwrap()
        .is_some());
    let mut foreign = next.job.clone();
    foreign.plan_id = original.plan_id.clone();
    assert!(store.project_instruction_ancestry(&foreign).is_err());
    let mut cycle = next.job.clone();
    cycle.original.request.topic = Some(format!("supervisor-response:{}", cycle.id));
    cycle.original.request.idempotency_key = format!("supervisor-response:{}", cycle.id);
    cycle.proposal_decision_id = Some(cycle.decision_id.clone());
    let key = format!("supervisor-response:{}", cycle.id);
    store
        .db
        .execute(
            "UPDATE metadata SET value=?2 WHERE key=?1",
            rusqlite::params![key, encode(&cycle).unwrap()],
        )
        .unwrap();
    let failure = store
        .project_instruction_ancestry(&cycle)
        .err()
        .expect("Cycle must fail");
    assert!(failure.to_string().contains("cycle"));
    store
        .db
        .execute(
            "UPDATE metadata SET value=?2 WHERE key=?1",
            rusqlite::params![key, encode(&next.job).unwrap()],
        )
        .unwrap();
    let current = store.decision(&original.id).unwrap();
    store
        .revoke(
            &current.id,
            current.version,
            "Human",
            "Withdraw the project instruction",
        )
        .unwrap();
    assert!(store.project_instruction_ancestry(&next.job).is_err());
}

#[test]
fn future_descendant_does_not_hide_source_drift_or_removed_configuration() {
    for remove in [false, true] {
        let (tmp, mut store, _p, _original, next) = followup(SupervisorResponseAction::Clarify);
        if remove {
            let paths = crate::ProjectPaths::from_root(tmp.path());
            let mut cfg = crate::load_canonical_config(&paths.config_path).unwrap();
            cfg.automation.coordinator.as_mut().unwrap().prd_files = vec!["prd.json".into()];
            crate::save_canonical_config(&paths, &cfg).unwrap();
            assert!(store.project_instruction_ancestry(&next.job).is_err());
        } else {
            std::fs::write(tmp.path().join("second.json"), br#"{"tasks":[]}"#).unwrap();
            let proposed = replan(&store, &next);
            deliver(&mut store, &next, &proposed);
            let job = response(&store, &next.job.id);
            assert_eq!(job.status, "failed");
            assert!(
                job.detail.contains("outside its versioned plan"),
                "{}",
                job.detail
            );
        }
    }
}
