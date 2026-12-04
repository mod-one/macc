use super::*;

#[test]
fn deferred_verification_preserves_exact_criteria_and_cannot_claim_delivery() {
    let (_tmp, store, mut plan, context) = fixture();
    plan.graph["tasks"][0]["acceptance_criteria"] =
        json!(["Validate Windows 24H2 on an interactive desktop"]);
    let mut response = replan(&plan, &context);
    response.deferred_verifications = vec![DeferredVerification {
        task_id: "VERIFY-WINDOWS".into(),
        source_task_id: "A".into(),
        criteria: vec!["Validate Windows 24H2 on an interactive desktop".into()],
    }];
    response.patch.as_mut().unwrap().operations.push(Operation::AddTask {
        task:json!({"id":"VERIFY-WINDOWS", "category":"verification", "acceptance_criteria":["Validate Windows 24H2 on an interactive desktop"], "blocked_on_external":{"reason":"No supported desktop available", "clears_when":"Windows 24H2 interactive desktop is available"}}),
    });
    assert!(validate_proposal(&store, &plan, &context.job.original, &response).is_ok());
    let Operation::AddTask { task } = response
        .patch
        .as_mut()
        .unwrap()
        .operations
        .last_mut()
        .unwrap()
    else {
        panic!()
    };
    task["passes"] = json!(true);
    assert!(validate_proposal(&store, &plan, &context.job.original, &response).is_err());
    let Operation::AddTask { task } = response
        .patch
        .as_mut()
        .unwrap()
        .operations
        .last_mut()
        .unwrap()
    else {
        panic!()
    };
    task.as_object_mut().unwrap().remove("passes");
    task["acceptance_criteria"] = json!(["Validate Linux instead"]);
    assert!(validate_proposal(&store, &plan, &context.job.original, &response).is_err());
}

#[test]
fn missing_criteria_and_removed_gates_fail_closed() {
    let (_tmp, store, mut plan, context) = fixture();
    plan.graph["tasks"][0]["acceptance_criteria"] = json!(["Existing criterion"]);
    let mut response = replan(&plan, &context);
    response.patch.as_mut().unwrap().operations = vec![Operation::UpdateTask {
        task_id: "A".into(),
        changes: BTreeMap::from([("acceptance_criteria".into(), json!([]))]),
    }];
    assert!(validate_proposal(&store, &plan, &context.job.original, &response).is_err());
    plan.graph["tasks"][0]["gate"] = json!({"kind":"approval"});
    response.patch.as_mut().unwrap().operations = vec![Operation::RemoveDependency {
        task_id: "B".into(),
        depends_on: "A".into(),
    }];
    assert!(validate_proposal(&store, &plan, &context.job.original, &response).is_err());
}

#[test]
fn config_effects_are_typed_and_deny_governance_secrets_and_unknown_paths() {
    let config = CanonicalConfig::default();
    for (pointer, value) in [
        ("/automation/coordinator/decisions/enabled", json!(false)),
        ("/tools/config/codex/api_key", json!("secret")),
        ("/tools/config/codex/approval_policy", json!("never")),
        ("/tools/config/codex/command", json!("arbitrary command")),
        ("/automation/coordinator/max_parallel", json!("invalid")),
        ("/automation/coordinator/max_dispatch", json!(0)),
    ] {
        let effect = ConfigurationEffect {
            expected_revision: transaction::revision(&config).unwrap(),
            changes: BTreeMap::from([(pointer.into(), value)]),
        };
        assert!(configured(config.clone(), &effect).is_err(), "{pointer}");
    }
    let effect = ConfigurationEffect {
        expected_revision: transaction::revision(&config).unwrap(),
        changes: BTreeMap::from([("/automation/coordinator/max_parallel".into(), json!(2))]),
    };
    assert_eq!(
        configured(config, &effect)
            .unwrap()
            .automation
            .coordinator
            .unwrap()
            .max_parallel,
        Some(2)
    );
}

#[test]
fn configuration_write_recovery_does_not_repeat_or_lose_application() {
    let (tmp, mut store, _plan, context) = fixture();
    deliver(&mut store, &context);
    let paths = crate::ProjectPaths::from_root(tmp.path());
    let config = crate::load_canonical_config(&paths.config_path).unwrap();
    let mut response = proposal(&context, SupervisorResponseAction::Context);
    response.configuration = Some(ConfigurationEffect {
        expected_revision: transaction::revision(&config).unwrap(),
        changes: BTreeMap::from([("/automation/coordinator/max_parallel".into(), json!(2))]),
    });
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &response)
        .unwrap();
    approve(&mut store, &context, false);
    // Simulate process loss after the canonical write but before the job receipt.
    transaction::update(&paths, None, |cfg| {
        *cfg = configured(cfg.clone(), response.configuration.as_ref().unwrap())?;
        Ok(())
    })
    .unwrap();
    drop(store);
    let mut store = Store::open(tmp.path()).unwrap();
    store.reconcile_supervisor_responses().unwrap();
    let job = store.supervised_response(&context.job.id).unwrap();
    assert_eq!(job.status, "applied", "{}", job.detail);
    assert!(job.configuration_applied);
    assert_eq!(
        store.decision(&job.decision_id).unwrap().resolution,
        context.job.original.resolution
    );
}

#[test]
fn native_effect_guard_rejects_replaced_patch_and_stale_parent() {
    let (_tmp, mut store, plan, context) = fixture();
    deliver(&mut store, &context);
    let response = replan(&plan, &context);
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &response)
        .unwrap();
    let job = store.supervised_response(&context.job.id).unwrap();
    let child = store
        .decision(job.proposal_decision_id.as_deref().unwrap())
        .unwrap();
    assert!(store
        .guard_supervisor_response_effects(&child.request, response.patch.as_ref())
        .is_ok());
    let mut altered = response.patch.clone().unwrap();
    altered.reason = "Different effects".into();
    assert!(store
        .guard_supervisor_response_effects(&child.request, Some(&altered))
        .is_err());
    let source = store.decision(&context.job.decision_id).unwrap();
    store
        .answer_details(
            &source.id,
            source.version,
            &AnswerInput {
                response_mode: Some(AnswerMode::Custom),
                text: "Stop, use a different plan".into(),
                ..Default::default()
            },
            "Human",
            &policy(&store.root).unwrap(),
        )
        .unwrap();
    assert!(store
        .guard_supervisor_response_effects(&child.request, response.patch.as_ref())
        .is_err());
}

#[test]
fn restart_recovers_child_commit_before_its_job_link_was_saved() {
    let (tmp, mut store, plan, context) = fixture();
    deliver(&mut store, &context);
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &replan(&plan, &context))
        .unwrap();
    approve(&mut store, &context, true);
    let mut job = store.supervised_response(&context.job.id).unwrap();
    job.proposal_decision_id = None;
    store.save_supervised_response(&job).unwrap();
    drop(store);
    let mut store = Store::open(tmp.path()).unwrap();
    store.reconcile_supervisor_responses().unwrap();
    let job = store.supervised_response(&context.job.id).unwrap();
    assert_eq!(job.status, "applied", "{}", job.detail);
    assert!(job.proposal_decision_id.is_some());
    assert_eq!(
        store.plan(&plan.id).unwrap().graph_version,
        plan.graph_version + 1
    );
}

#[test]
fn changed_model_context_retains_diagnosis_without_applying_effects() {
    for changed in ["configuration", "graph"] {
        let (tmp, mut store, plan, context) = fixture();
        deliver(&mut store, &context);
        if changed == "configuration" {
            transaction::update(
                &crate::ProjectPaths::from_root(tmp.path()),
                None,
                |config| {
                    config.automation.coordinator.as_mut().unwrap().max_parallel = Some(2);
                    Ok(())
                },
            )
            .unwrap();
        } else {
            let patch = replan(&plan, &context).patch.unwrap();
            store
                .apply_patch(
                    &plan.id,
                    &patch,
                    &crate::coordinator::model::TaskRegistry::default(),
                    "Human",
                )
                .unwrap();
            store.project(tmp.path()).unwrap();
        }
        let response = proposal(&context, SupervisorResponseAction::KeepBlocked);
        store
            .complete_supervisor_response(&context.job.id, "supervisor", &response)
            .unwrap();
        let job = store.supervised_response(&context.job.id).unwrap();
        assert_eq!(job.status, "failed", "{changed}: {}", job.detail);
        assert!(job.detail.contains("context changed"), "{}", job.detail);
        assert_eq!(job.interpretation, response.interpretation);
        assert!(job.acknowledged_at.is_some());
        assert!(job.proposal_decision_id.is_none());
        assert_eq!(
            store.decision(&job.decision_id).unwrap(),
            context.job.original
        );
    }
}

#[test]
fn unresolved_parent_link_is_metadata_not_patch_authority() {
    let (_tmp, store, plan, context) = fixture();
    let mut response = replan(&plan, &context);
    let patch = response.patch.as_mut().unwrap();
    patch.decision_refs.push(context.job.decision_id.clone());
    assert!(validate_proposal(&store, &plan, &context.job.original, &response).is_err());
    let patch = response.patch.as_mut().unwrap();
    patch.decision_refs.clear();
    patch.operations.push(Operation::BindDecision {
        task_id: "A".into(),
        decision_id: context.job.decision_id.clone(),
        version: context.job.answer_version,
    });
    assert!(validate_proposal(&store, &plan, &context.job.original, &response).is_err());
    let patch = response.patch.as_mut().unwrap();
    patch.operations.pop();
    patch.operations.push(Operation::AddTask {
        task:json!({"id":"VERIFY", "category":"verification", "source_decision":{"id":context.job.decision_id,"version":context.job.answer_version}}),
    });
    assert!(validate_proposal(&store, &plan, &context.job.original, &response).is_ok());
}

#[test]
fn context_acknowledgement_is_no_change_not_applied_effects() {
    let (_tmp, mut store, plan, context) = fixture();
    deliver(&mut store, &context);
    store
        .complete_supervisor_response(
            &context.job.id,
            "supervisor",
            &proposal(&context, SupervisorResponseAction::Context),
        )
        .unwrap();
    approve(&mut store, &context, false);
    store.reconcile_supervisor_responses().unwrap();
    let job = store.supervised_response(&context.job.id).unwrap();
    assert_eq!(job.status, "no_change", "{}", job.detail);
    assert!(job.applied_at.is_none());
    assert!(job.detail.contains("Context acknowledged"));
    let parent = store.decision(&job.decision_id).unwrap();
    assert_eq!(parent.status, "resolved");
    assert_eq!(parent.resolution, context.job.original.resolution);
    assert_eq!(
        store.plan(&plan.id).unwrap().graph_version,
        plan.graph_version
    );
}

#[test]
fn replan_cannot_change_unrelated_tasks_or_expand_writable_paths() {
    let (_tmp, store, mut plan, context) = fixture();
    let mut response = replan(&plan, &context);
    let mut source = context.job.original.clone();
    response.patch.as_mut().unwrap().operations = vec![
        Operation::AddTask {
            task: json!({"id":"VERIFY", "dependencies":["A"]}),
        },
        Operation::AddDependency {
            task_id: "B".into(),
            depends_on: "VERIFY".into(),
        },
    ];
    assert!(validate_proposal(&store, &plan, &source, &response).is_ok());
    let child = proposal_request(&store, &context.job, &response).unwrap();
    assert!(child.affected_tasks.contains(&"B".into()));
    assert!(child.affected_tasks.contains(&"VERIFY".into()));
    assert!(!child.affected_tasks.contains(&"C".into()));
    response.patch.as_mut().unwrap().operations = vec![Operation::UpdateTask {
        task_id: "C".into(),
        changes: BTreeMap::from([("notes".into(), json!("Unrelated change"))]),
    }];
    assert!(validate_proposal(&store, &plan, &source, &response).is_err());
    source.request.affected_tasks.push("C".into());
    assert!(validate_proposal(&store, &plan, &source, &response).is_ok());
    plan.graph["tasks"][0]["change_scope"] = json!({"allowed_paths":["src/client"]});
    response.patch.as_mut().unwrap().operations = vec![Operation::UpdateTask {
        task_id: "A".into(),
        changes: BTreeMap::from([("change_scope".into(), json!({"allowed_paths":["."]}))]),
    }];
    assert!(validate_proposal(&store, &plan, &source, &response).is_err());
    response.patch.as_mut().unwrap().operations = vec![Operation::AddTask {
        task: json!({"id":"D", "change_scope":{"allowed_paths":["."]}}),
    }];
    assert!(validate_proposal(&store, &plan, &source, &response).is_err());
    response.patch.as_mut().unwrap().operations = vec![Operation::AddTask {
        task: json!({"id":"D", "change_scope":{"allowed_paths":["src/client"]}}),
    }];
    assert!(validate_proposal(&store, &plan, &source, &response).is_ok());
}
