use super::*;

fn deferred(plan: &mut Plan, context: &SupervisorResponseContext) -> SupervisorResponseProposal {
    plan.graph["tasks"][0]["acceptance_criteria"] = json!(["Verify on the supported desktop"]);
    let mut response = replan(plan, context);
    response.deferred_verifications = vec![DeferredVerification {
        task_id: "VERIFY".into(),
        source_task_id: "A".into(),
        criteria: vec!["Verify on the supported desktop".into()],
    }];
    response.patch.as_mut().unwrap().operations = vec![Operation::AddTask {
        task: json!({"id":"VERIFY", "category":"verification", "dependencies":["A"],
            "acceptance_criteria":["Verify on the supported desktop"]}),
    }];
    response
}

#[test]
fn every_deferral_requires_an_explicit_native_condition_not_just_a_dependency() {
    let (_tmp, store, mut plan, context) = fixture();
    let response = deferred(&mut plan, &context);
    let missing = validate_proposal(&store, &plan, &context.job.original, &response).unwrap_err();
    assert!(missing.to_string().contains("VERIFY"));
    assert!(missing.to_string().contains("reviewed repair"));
    for condition in [
        json!(null),
        json!({"reason":"Missing environment"}),
        json!({"reason":"", "clears_when":"Desktop available"}),
        json!({"reason":"Missing environment", "clears_when":" "}),
        json!({"reason":"Missing environment", "clears_when":"Desktop available", "source":"operator"}),
        json!({"reason":"Missing environment", "clears_when":"Desktop available", "cleared":true}),
    ] {
        let mut proposal = response.clone();
        let Operation::AddTask { task } = &mut proposal.patch.as_mut().unwrap().operations[0]
        else {
            panic!()
        };
        task["blocked_on_external"] = condition.clone();
        assert!(
            validate_proposal(&store, &plan, &context.job.original, &proposal).is_err(),
            "{condition}"
        );
    }
    let mut proposal = response;
    let Operation::AddTask { task } = &mut proposal.patch.as_mut().unwrap().operations[0] else {
        panic!()
    };
    task["blocked_on_external"] = json!({"reason":"Missing environment", "clears_when":"Windows 24H2 interactive desktop is available"});
    assert!(validate_proposal(&store, &plan, &context.job.original, &proposal).is_ok());
}

#[test]
fn legacy_applied_obligation_is_surfaced_without_inventing_a_condition() {
    let (tmp, mut store, mut plan, context) = fixture();
    let response = deferred(&mut plan, &context);
    // Historical records remain deserializable. Do not silently bless or
    // manufacture a condition for an already-applied older proposal.
    let encoded = serde_json::to_value(&response).unwrap();
    let mut job = context.job.clone();
    job.proposal = Some(serde_json::from_value(encoded).unwrap());
    job.status = "applied".into();
    store.save_supervised_response(&job).unwrap();
    let mut registry: crate::coordinator::model::TaskRegistry =
        serde_json::from_value(json!({"tasks":[
            {"id":"A", "state":"merged"}, {"id":"VERIFY", "state":"todo", "dependencies":["A"]}
        ]}))
        .unwrap();
    let original = registry.clone();
    let error = crate::prd_queue::sync_dependencies(
        tmp.path(),
        &tmp.path().join(&plan.source),
        &mut registry,
    )
    .unwrap_err();
    assert!(error.to_string().contains("reviewed repair"));
    assert!(error.to_string().contains(&job.id));
    assert_eq!(registry, original);
    // A native reviewed repair supplies the condition; the legacy job itself
    // is not rewritten or treated as evidence of completion.
    registry.tasks[1].blocked_on_external = Some(
        serde_json::from_value(json!({
            "reason":"Missing supported desktop", "clears_when":"Windows 24H2 desktop available"
        }))
        .unwrap(),
    );
    crate::prd_queue::sync_dependencies(tmp.path(), &tmp.path().join(&plan.source), &mut registry)
        .unwrap();
    assert!(!registry.tasks[1].external_block_is_cleared());
    assert!(!registry.tasks[1].satisfies_dependants());
}

#[test]
fn invalid_legacy_proposal_keeps_diagnosis_but_applies_no_effects() {
    let (_tmp, mut store, mut plan, context) = fixture();
    deliver(&mut store, &context);
    // The durable plan has no criteria, so use a non-empty criterion already
    // in the original contract (its task ID) to reach condition validation.
    let mut response = deferred(&mut plan, &context);
    response.deferred_verifications[0].criteria = vec!["A".into()];
    let Operation::AddTask { task } = &mut response.patch.as_mut().unwrap().operations[0] else {
        panic!()
    };
    task["acceptance_criteria"] = json!(["A"]);
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &response)
        .unwrap();
    let job = store.supervised_response(&context.job.id).unwrap();
    assert_eq!(job.status, "failed", "{}", job.detail);
    assert!(
        job.detail.contains("structured resumption condition"),
        "{}",
        job.detail
    );
    assert_eq!(job.interpretation, response.interpretation);
    assert!(job.acknowledged_at.is_some());
    assert!(job.applied_at.is_none());
    assert!(job.proposal_decision_id.is_none());
    assert_eq!(
        store.plan(&plan.id).unwrap().graph_version,
        plan.graph_version
    );
}

#[test]
fn deferred_condition_blocks_dispatch_until_native_clearance_without_passing_verification() {
    use crate::coordinator::{
        model::TaskRegistry,
        task_selector::{reconcile_task_blocks, select_next_ready_task_typed, TaskSelectorConfig},
    };
    let mut registry: TaskRegistry = serde_json::from_value(json!({"tasks":[
        {"id":"CORE", "state":"merged"},
        {"id":"VERIFY", "state":"todo", "category":"verification", "dependencies":["CORE"],
            "acceptance_criteria":["Run the supported Windows checks"],
            "blocked_on_external":{"reason":"No supported desktop", "clears_when":"Windows 24H2 interactive desktop is available"}},
        {"id":"CONSUMER", "state":"todo", "dependencies":["VERIFY"]},
        {"id":"INDEPENDENT", "state":"todo"}
    ]})).unwrap();
    let selector = TaskSelectorConfig {
        enabled_tools: vec!["codex".into()],
        default_tool: "codex".into(),
        max_parallel: 1,
        ..Default::default()
    };
    reconcile_task_blocks(&mut registry, "now");
    assert_eq!(
        registry.tasks[1].task_runtime.last_error_code.as_deref(),
        Some("E904")
    );
    assert_eq!(
        registry.tasks[2].task_runtime.last_error_code.as_deref(),
        Some("E905")
    );
    assert_eq!(
        select_next_ready_task_typed(&registry, &selector)
            .unwrap()
            .id,
        "INDEPENDENT"
    );
    registry.tasks[3].state = "merged".into();
    assert!(select_next_ready_task_typed(&registry, &selector).is_none());
    let verification = &mut registry.tasks[1];
    let block = verification.blocked_on_external.as_ref().unwrap();
    verification.task_runtime.external_block_resolution =
        Some(crate::coordinator::model::ExternalBlockResolution {
            evidence: "Observed supported Windows desktop".into(),
            resolved_at: "now".into(),
            block_reason: block.reason.clone(),
            block_digest: Some(digest(block)),
            ..Default::default()
        });
    reconcile_task_blocks(&mut registry, "later");
    assert_eq!(
        select_next_ready_task_typed(&registry, &selector)
            .unwrap()
            .id,
        "VERIFY"
    );
    assert!(!registry.tasks[1].satisfies_dependants());
    assert!(!registry.tasks[2].satisfies_dependants());
    assert_eq!(
        registry.tasks[1].extra["acceptance_criteria"],
        json!(["Run the supported Windows checks"])
    );
    assert!(registry.tasks[1].task_runtime.gate_verdict.is_none());
}

#[test]
fn historical_deferrals_do_not_resurrect_completed_or_natively_retired_obligations() {
    for action in ["complete", "retire", "remove_condition", "unrelated"] {
        let (tmp, mut store, mut plan, context) = fixture();
        let response = deferred(&mut plan, &context);
        let current = store
            .apply_patch(
                &plan.id,
                response.patch.as_ref().unwrap(),
                &Default::default(),
                "Human",
            )
            .unwrap();
        store.project(tmp.path()).unwrap();
        let mut job = context.job.clone();
        job.status = "applied".into();
        job.proposal = Some(response);
        store.save_supervised_response(&job).unwrap();
        let mut registry: crate::coordinator::model::TaskRegistry =
            serde_json::from_value(current.graph.clone()).unwrap();
        if action == "complete" {
            registry.find_task_mut("VERIFY").unwrap().state = "merged".into();
        } else {
            let operation = match action {
                "retire" => Operation::DisableTask {
                    task_id: "VERIFY".into(),
                },
                "remove_condition" => Operation::UpdateTask {
                    task_id: "VERIFY".into(),
                    changes: BTreeMap::from([("blocked_on_external".into(), Value::Null)]),
                },
                _ => Operation::UpdateTask {
                    task_id: "A".into(),
                    changes: BTreeMap::from([("notes".into(), json!("Unrelated approved update"))]),
                },
            };
            let patch = Patch {
                plan_id: plan.id.clone(),
                base_graph_version: current.graph_version,
                idempotency_key: format!("later-{action}"),
                reason: "Explicitly reviewed change".into(),
                operations: vec![operation],
                decision_refs: vec![],
                metadata_changes: BTreeMap::new(),
            };
            store
                .apply_patch(&plan.id, &patch, &Default::default(), "Human")
                .unwrap();
            store.project(tmp.path()).unwrap();
        }
        let result = crate::prd_queue::sync_dependencies(
            tmp.path(),
            &tmp.path().join(&plan.source),
            &mut registry,
        );
        if action == "unrelated" {
            assert!(result.unwrap_err().to_string().contains("reviewed repair"));
        } else {
            result.unwrap_or_else(|e| panic!("{action}: {e}"));
        }
    }
}
