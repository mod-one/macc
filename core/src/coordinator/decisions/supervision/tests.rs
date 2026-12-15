use super::*;

#[test]
fn secure_unblock_instruction_preserves_draft_without_fabricating_authority() {
    let (tmp, mut store, _plan, mut reg, mut p) = super::super::tests::fixture();
    p.trust_mode = "secure_approval".into();
    p.trust_registry = Some(tmp.path().join("isolated-trust.json"));
    let _guard = super::super::secure::test_registry(
        p.trust_registry.clone().unwrap(),
        TrustRegistry {
            broker: None,
            allowed_signers: tmp.path().join("signers"),
            roles: BTreeMap::new(),
            required_roles: BTreeMap::new(),
        },
    );
    let paths = crate::ProjectPaths::from_root(tmp.path());
    let mut cfg = crate::load_canonical_config(&paths.config_path).unwrap();
    cfg.automation.coordinator.as_mut().unwrap().decisions = Some(p.clone());
    crate::save_canonical_config(&paths, &cfg).unwrap();
    reg.find_task_mut("A").unwrap().state = "blocked".into();
    crate::coordinator::state::coordinator_state_registry_save(
        tmp.path(),
        &BTreeMap::new(),
        &reg.to_value().unwrap(),
    )
    .unwrap();
    let exact = "  Use the current configuration.\nDefer checks, never mark them passed.  ";
    let d = submit_unblock_instruction(tmp.path(), "A", exact, "Original observation").unwrap();
    assert_eq!(d.request.response_draft.as_deref(), Some(exact));
    assert!(d.resolution.is_none());
    assert!(d.accepts_human_response());
    assert!(store.supervisor_responses().unwrap().is_empty());
    let input = AnswerInput {
        response_mode: Some(AnswerMode::Custom),
        text: exact.into(),
        ..Default::default()
    };
    assert_eq!(answer_challenge(&d, &input, &p)["answer"]["text"], exact);
    assert!(store
        .answer_details(&d.id, d.version, &input, "Human", &p)
        .is_err());
    assert_eq!(
        submit_unblock_instruction(tmp.path(), "A", exact, "Original observation")
            .unwrap()
            .id,
        d.id
    );
    assert_eq!(
        registry_for_plan(tmp.path(), &store.plan(&d.plan_id).unwrap())
            .unwrap()
            .find_task("A")
            .unwrap()
            .state,
        "blocked"
    );
    store.verify().unwrap();
}

fn request(key: &str, kind: &str) -> Request {
    let mut value = json!({"idempotency_key":key,"task_id":"A","kind":kind,"question":"How should the current environment be handled?","risk":"high","investigated":["Read the declared environment requirement"],"recommendation":"Retain independent verification"});
    if kind == "intervention" {
        value["intervention"] = json!({"action":"Provide the supported environment","inaccessible_reason":"The worker cannot provision the device","expected_result":"A supported device is available"});
    }
    serde_json::from_value(value).unwrap()
}

#[test]
fn text_only_is_neutral_durable_and_not_an_automatic_worker_retry() {
    let (tmp, mut store, plan, _, p) = super::super::tests::fixture();
    let d = store
        .submit(
            &plan,
            request("neutral", "intervention"),
            "worker",
            "agent",
            &p,
        )
        .unwrap();
    let input = AnswerInput {
        text: "Use the existing environment.\nReport verification as deferred, not passed.".into(),
        ..Default::default()
    };
    let answered = store
        .answer_details(&d.id, d.version, &input, "Human", &p)
        .unwrap();
    assert_eq!(answered.status, "awaiting_supervisor");
    assert_eq!(answered.resolution.as_ref().unwrap().text, input.text);
    assert!(answered.resolution.as_ref().unwrap().fields.is_empty());
    assert_eq!(
        store
            .answer_details(&d.id, d.version, &input, "Human", &p)
            .unwrap(),
        answered
    );
    let plan = store.plan(&plan.id).unwrap();
    assert!(store.context(&plan, "A", "new", "dev", &p).is_err());
    assert!(store.context(&plan, "B", "new", "dev", &p).is_err());
    assert!(store.context(&plan, "C", "new", "dev", &p).is_ok());
    let jobs = store.supervisor_responses().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status, "queued");
    assert!(jobs[0].delivered_at.is_none());
    drop(store);
    let store = Store::open(tmp.path()).unwrap();
    assert_eq!(store.supervisor_responses().unwrap(), jobs);
}

#[test]
fn custom_rejects_implicit_options_actions_and_patch_acceptance() {
    let (_tmp, mut store, plan, _, p) = super::super::tests::fixture();
    let d = store
        .submit(
            &plan,
            request("no-forged-facts", "intervention"),
            "worker",
            "agent",
            &p,
        )
        .unwrap();
    for mut input in [
        AnswerInput {
            option: Some("ready".into()),
            ..Default::default()
        },
        AnswerInput {
            fields: BTreeMap::from([("performed".into(), "yes".into())]),
            ..Default::default()
        },
        AnswerInput {
            apply_patch: true,
            ..Default::default()
        },
    ] {
        input.text = "Use the current configuration".into();
        assert!(store
            .answer_details(&d.id, d.version, &input, "Human", &p)
            .is_err());
    }
    assert!(store.supervisor_responses().unwrap().is_empty());
    assert!(store.decision(&d.id).unwrap().resolution.is_none());
}

#[test]
fn structured_result_still_requires_explicit_completed_observation() {
    let (_tmp, mut store, plan, _, p) = super::super::tests::fixture();
    let d = store
        .submit(
            &plan,
            request("observation", "intervention"),
            "worker",
            "agent",
            &p,
        )
        .unwrap();
    let mut input = AnswerInput {
        response_mode: Some(AnswerMode::Structured),
        text: "The action was performed".into(),
        ..Default::default()
    };
    assert!(store
        .answer_details(&d.id, d.version, &input, "Human", &p)
        .is_err());
    input.fields = BTreeMap::from([
        (RESPONSE_MODE.into(), "completed".into()),
        ("performed".into(), "yes".into()),
        ("result".into(), "Observed build 26100".into()),
    ]);
    assert_eq!(
        store
            .answer_details(&d.id, d.version, &input, "Human", &p)
            .unwrap()
            .status,
        "resolved"
    );
    assert!(store.supervisor_responses().unwrap().is_empty());
}

#[test]
fn queue_claim_is_exclusive_and_an_ack_is_not_inferred() {
    let (_tmp, mut store, plan, _, p) = super::super::tests::fixture();
    let d = store
        .submit(
            &plan,
            request("claim", "intervention"),
            "worker",
            "agent",
            &p,
        )
        .unwrap();
    store
        .answer_details(
            &d.id,
            d.version,
            &AnswerInput {
                text: "Prepare a plan revision".into(),
                ..Default::default()
            },
            "Human",
            &p,
        )
        .unwrap();
    let context = store
        .claim_supervisor_response("supervisor-one")
        .unwrap()
        .unwrap();
    let contract_ids = context.payload["contracts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|task| task["id"].as_str())
        .collect::<Vec<_>>();
    assert!(contract_ids.contains(&"A"));
    assert!(
        contract_ids.contains(&"B"),
        "The supervisor needs dependent contracts to preserve their verification gates"
    );
    assert!(
        !contract_ids.contains(&"C"),
        "Unrelated contracts do not spend the context budget"
    );
    assert!(store
        .claim_supervisor_response("supervisor-two")
        .unwrap()
        .is_none());
    assert!(store
        .record_supervisor_delivery(&context.job.id, "supervisor-two", "prompt")
        .is_err());
    store
        .record_supervisor_delivery(&context.job.id, "supervisor-one", "prompt")
        .unwrap();
    let job = store.supervisor_responses().unwrap().remove(0);
    assert!(job.delivered_at.is_some());
    assert!(job.acknowledged_at.is_none());
    assert!(job.applied_at.is_none());
    store.verify().unwrap();
}

#[test]
fn newer_answer_supersedes_unclaimed_work_without_mutating_the_old_message() {
    let (_tmp, mut store, plan, _, p) = super::super::tests::fixture();
    let d = store
        .submit(
            &plan,
            request("replace", "intervention"),
            "worker",
            "agent",
            &p,
        )
        .unwrap();
    let answer = |text: &str| AnswerInput {
        response_mode: Some(AnswerMode::Custom),
        text: text.into(),
        ..Default::default()
    };
    let old = store
        .answer_details(
            &d.id,
            d.version,
            &answer("Keep the old environment"),
            "Human",
            &p,
        )
        .unwrap();
    store
        .answer_details(
            &d.id,
            old.version,
            &answer("Use the current environment instead"),
            "Human",
            &p,
        )
        .unwrap();
    let context = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    assert_eq!(
        context.job.original.resolution.unwrap().text,
        "Use the current environment instead"
    );
    let jobs = store.supervisor_responses().unwrap();
    assert_eq!(jobs[0].status, "superseded");
    assert_eq!(
        jobs[0].original.resolution.as_ref().unwrap().text,
        "Keep the old environment"
    );
}

#[test]
fn journal_detects_fabricated_supervisor_effect_receipts() {
    let (_tmp, mut store, plan, _, p) = super::super::tests::fixture();
    let d = store
        .submit(
            &plan,
            request("integrity", "intervention"),
            "worker",
            "agent",
            &p,
        )
        .unwrap();
    store
        .answer_details(
            &d.id,
            d.version,
            &AnswerInput {
                text: "Please reconsider".into(),
                ..Default::default()
            },
            "Human",
            &p,
        )
        .unwrap();
    store.db.execute("UPDATE metadata SET value=json_set(value,'$.status','applied') WHERE key LIKE 'supervisor-response:%'",[]).unwrap();
    assert!(store.verify().is_err());
}

#[test]
fn deferred_windows_check_remains_an_obligation_while_implementation_can_continue() {
    let (tmp, mut store, plan, reg, mut p) = super::super::tests::fixture();
    p.human_question_min_risk = Consultation::NeverAsk;
    let paths = crate::ProjectPaths::from_root(tmp.path());
    let mut cfg = crate::load_canonical_config(&paths.config_path).unwrap();
    cfg.automation.coordinator.as_mut().unwrap().decisions = Some(p.clone());
    crate::save_canonical_config(&paths, &cfg).unwrap();
    let windows = "Verify the packaged application on Windows 11 24H2 x64";
    let initial = Patch {
        plan_id: plan.id.clone(),
        base_graph_version: plan.graph_version,
        idempotency_key: "windows-contract".into(),
        reason: "Fixture contract".into(),
        decision_refs: vec![],
        metadata_changes: BTreeMap::new(),
        operations: vec![Operation::UpdateTask {
            task_id: "A".into(),
            changes: BTreeMap::from([(
                "acceptance_criteria".into(),
                json!(["Build the implementation", windows]),
            )]),
        }],
    };
    store
        .apply_patch(&plan.id, &initial, &reg, "Human")
        .unwrap();
    store.project(tmp.path()).unwrap();
    let plan = store.plan(&plan.id).unwrap();
    let d = store
        .submit(
            &plan,
            request("windows-response", "intervention"),
            "worker",
            "agent",
            &p,
        )
        .unwrap();
    let exact = "Use the current configuration. Defer Windows 24H2 verification, produce a report, and continue feasible implementation.";
    store
        .answer_details(
            &d.id,
            d.version,
            &AnswerInput {
                response_mode: Some(AnswerMode::Custom),
                text: exact.into(),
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
    store
        .record_supervisor_delivery(&context.job.id, "supervisor", "prompt")
        .unwrap();
    let proposal = SupervisorResponseProposal {
        classification: None,
        verification: None,
        acknowledgement: context.digest,
        interpretation: "Continue implementation without claiming supported-environment acceptance"
            .into(),
        action: SupervisorResponseAction::Replan,
        configuration: None,
        clarification: None,
        deferred_verifications: vec![DeferredVerification {
            task_id: "VERIFY-WINDOWS".into(),
            source_task_id: "A".into(),
            criteria: vec![windows.into()],
        }],
        patch: Some(Patch {
            plan_id: plan.id.clone(),
            base_graph_version: plan.graph_version,
            idempotency_key: "defer-windows".into(),
            reason: "Keep supported environment verification as a future obligation".into(),
            decision_refs: vec![],
            metadata_changes: BTreeMap::new(),
            operations: vec![
                Operation::UpdateTask {
                    task_id: "A".into(),
                    changes: BTreeMap::from([
                        (
                            "acceptance_criteria".into(),
                            json!(["Build the implementation"]),
                        ),
                        (
                            "result".into(),
                            json!(
                                "Implementation and report; Windows acceptance remains unverified"
                            ),
                        ),
                    ]),
                },
                Operation::AddTask {
                    task: json!({"id":"VERIFY-WINDOWS","title":"Verify the supported Windows environment","category":"verification","dependencies":["A"],"acceptance_criteria":[windows],"blocked_on_external":{"reason":"Supported Windows environment not yet available","clears_when":"Windows 11 24H2 x64 is available"}}),
                },
                Operation::AddDependency {
                    task_id: "B".into(),
                    depends_on: "VERIFY-WINDOWS".into(),
                },
            ],
        }),
    };
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &proposal)
        .unwrap();
    let job = store.supervised_response(&context.job.id).unwrap();
    assert_eq!(job.status, "applied", "{}", job.detail);
    let current = store.plan(&plan.id).unwrap();
    let verification = super::super::graph::task(&current.graph, "VERIFY-WINDOWS").unwrap();
    assert_eq!(verification["acceptance_criteria"], json!([windows]));
    assert!(verification.get("state").is_none());
    assert!(verification.get("passes").is_none());
    assert!(verification.get("blocked_on_external").is_some());
    assert!(
        super::super::graph::task(&current.graph, "B").unwrap()["dependencies"]
            .as_array()
            .unwrap()
            .contains(&json!("VERIFY-WINDOWS"))
    );
    assert!(
        super::super::graph::task(&current.graph, "C").unwrap()["dependencies"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let worker = store
        .context(&current, "A", "fresh-worker", "dev", &p)
        .unwrap();
    assert!(worker.render().contains(exact));
    assert_eq!(
        store.decision(&d.id).unwrap().resolution.unwrap().text,
        exact
    );
    store.verify().unwrap();
}

#[test]
fn a_response_claimed_by_an_exited_supervisor_is_reclaimed_at_once() {
    let (_tmp, mut store, plan, _, p) = super::super::tests::fixture();
    let d = store
        .submit(
            &plan,
            request("dead-owner", "intervention"),
            "worker",
            "agent",
            &p,
        )
        .unwrap();
    store
        .answer_details(
            &d.id,
            d.version,
            &AnswerInput {
                text: "Prepare a plan revision".into(),
                ..Default::default()
            },
            "Human",
            &p,
        )
        .unwrap();
    // A supervisor that has exited (its PID is gone) still holds a long lease.
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = child.id();
    child.wait().unwrap();
    let dead = format!("supervisor-pid-{dead_pid}@1-00000000-0000-0000-0000-000000000000");
    assert!(!supervisor_owner_alive(&dead));
    let first = store.claim_supervisor_response(&dead).unwrap().unwrap();
    assert!(first.job.lease_until > chrono::Utc::now().timestamp() + 60);

    // The restarted supervisor reclaims it without waiting for the lease.
    let live = supervisor_response_owner();
    assert!(supervisor_owner_alive(&live));
    let second = store.claim_supervisor_response(&live).unwrap().unwrap();
    assert_eq!(second.job.id, first.job.id);
    assert_eq!(second.job.owner.as_deref(), Some(live.as_str()));
    assert!(
        second.job.detail.contains("interrupted"),
        "{}",
        second.job.detail
    );

    // A live owner keeps its claim exclusive.
    assert!(store
        .claim_supervisor_response(&supervisor_response_owner())
        .unwrap()
        .is_none());
    // A reused PID with another start identity is not the owner.
    let reused = format!(
        "supervisor-pid-{}@not-this-start-00000000",
        std::process::id()
    );
    assert!(!supervisor_owner_alive(&reused));
}

#[test]
fn a_supervisor_question_about_an_operator_instruction_reaches_the_inbox_under_never_ask() {
    let (tmp, mut store, plan, _, mut p) = super::super::tests::fixture();
    // The policy of the incident run: never ask the operator.
    p.human_question_min_risk = Consultation::NeverAsk;
    let p = super::super::configure(tmp.path(), p).unwrap();
    let d = store
        .submit(
            &plan,
            request("followup", "intervention"),
            "worker",
            "agent",
            &p,
        )
        .unwrap();
    store
        .answer_details(
            &d.id,
            d.version,
            &AnswerInput {
                text: "Keep the buttons; postpone provider callbacks".into(),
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
    store
        .record_supervisor_delivery(&context.job.id, "supervisor", "prompt")
        .unwrap();
    // The supervisor cannot settle the instruction alone and asks the operator.
    let proposal = SupervisorResponseProposal {
        classification: None,
        verification: None,
        acknowledgement: context.digest.clone(),
        interpretation: "The instruction names a contract owned by A".into(),
        action: SupervisorResponseAction::Clarify,
        patch: None,
        configuration: None,
        deferred_verifications: vec![],
        clarification: Some("Should MACC open a governed reconciliation scoped to A?".into()),
    };
    store
        .complete_supervisor_response(&context.job.id, "supervisor", &proposal)
        .unwrap();
    let topic = format!("{PREFIX}{}", context.job.id);
    let question = store
        .decisions(&plan.id)
        .unwrap()
        .into_iter()
        .find(|d| d.request.topic.as_deref() == Some(topic.as_str()))
        .expect("clarification filed");
    assert_eq!(
        question.status, "pending_human",
        "the operator started this exchange; never_ask must not hide it"
    );
}

#[test]
fn repeating_an_instruction_after_the_blocked_state_changed_is_a_new_request() {
    let (tmp, _store, _plan, mut reg, p) = super::super::tests::fixture();
    let paths = crate::ProjectPaths::from_root(tmp.path());
    let mut cfg = crate::load_canonical_config(&paths.config_path).unwrap();
    cfg.automation.coordinator.as_mut().unwrap().decisions = Some(p.clone());
    crate::save_canonical_config(&paths, &cfg).unwrap();
    let block = |reg: &mut crate::coordinator::model::TaskRegistry, message: &str| {
        let task = reg.find_task_mut("A").unwrap();
        task.state = "blocked".into();
        task.task_runtime
            .set_last_error_details("E903", "precondition", message);
        crate::coordinator::state::coordinator_state_registry_save(
            tmp.path(),
            &BTreeMap::new(),
            &reg.to_value().unwrap(),
        )
        .unwrap();
    };
    let exact = "Rebuild the discrepancies against the approved mockup.";
    block(&mut reg, "First precondition");
    let first = submit_unblock_instruction(tmp.path(), "A", exact, "").unwrap();
    // Same instruction, same blocked state: an idempotent replay.
    assert_eq!(
        submit_unblock_instruction(tmp.path(), "A", exact, "")
            .unwrap()
            .id,
        first.id
    );
    // The task was blocked again for another reason: the same words are a new
    // request about the new state, not a conflicting replay of the first.
    block(&mut reg, "Second precondition after a published replan");
    let second = submit_unblock_instruction(tmp.path(), "A", exact, "").unwrap();
    assert_ne!(second.id, first.id);
    assert!(second.request.context.contains("Second precondition"));
}
