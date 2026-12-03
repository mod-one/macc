//! Invoke real queue/policy/effect code with a deterministic local provider process.
use super::*;

#[path = "queue_fixture.rs"]
mod fixture;
use fixture::Queue;

#[tokio::test]
async fn empty_queue_needs_no_enabled_tool_and_does_not_create_a_workspace() {
    let mut q = Queue::new();
    q.fixture.canonical.tools.enabled.clear();
    q.save_config();
    assert!(!process_one(&q.paths, "supervisor-test").await.unwrap());
    assert!(!q.paths.root.join(".macc/log/supervisor/responses").exists());
    assert!(!q.received().exists());
}

#[tokio::test]
async fn recording_without_supervisor_and_disabled_policy_do_not_invoke_a_model() {
    let mut q = Queue::new();
    let job = q.enqueue();
    assert_eq!(job.status, "queued");
    assert_eq!(
        job.original.resolution.as_ref().unwrap().text,
        fixture::MESSAGE
    );
    assert!(job.original.resolution.as_ref().unwrap().fields.is_empty());
    assert!(job.delivered_at.is_none());
    // Native answer intake alone cannot launch the supervisor or any tool.
    assert!(!q.received().exists());
    assert!(!q.logs().exists());
    assert!(!q.paths.root.join(".macc/state/supervisor.pid").exists());
    q.fixture
        .canonical
        .automation
        .coordinator
        .as_mut()
        .unwrap()
        .decisions
        .as_mut()
        .unwrap()
        .enabled = false;
    q.save_config();
    assert!(!process_one(&q.paths, "supervisor-test").await.unwrap());
    assert_eq!(q.job(), job);
    assert!(!q.received().exists());
}

#[tokio::test]
async fn mock_custom_response_records_delivery_ack_and_native_approved_effects() {
    let q = Queue::new();
    let job = q.enqueue();
    let mut answer = proposal("__ACK__");
    answer["action"] = json!("replan");
    answer["patch"] = json!({
        "plan_id":q.plan.id,"base_graph_version":q.plan.graph_version,"idempotency_key":job.id,
        "reason":"Use current setup while retaining future checks","decision_refs":[],"metadata_changes":{},
        "operations":[
            {"op":"add_task","task":{"id":"VERIFY","category":"verification","dependencies":["A"],"acceptance_criteria":[fixture::CRITERION]}},
            {"op":"update_task","task_id":"A","changes":{"acceptance_criteria":[],"notes":"Use current environment; supported environment remains unverified"}}
        ]
    });
    answer["configuration"] = json!({"expected_revision":macc_core::config::transaction::revision(&q.fixture.canonical).unwrap(),"changes":{"/automation/coordinator/max_parallel":2}});
    answer["deferred_verifications"] =
        json!([{"task_id":"VERIFY","source_task_id":"A","criteria":[fixture::CRITERION]}]);
    q.answer(&answer);
    let source_before = fs::read(q.paths.root.join("source.txt")).unwrap();
    let config_before = fs::read(&q.paths.config_path).unwrap();
    let prd_before = fs::read(q.paths.root.join("prd.json")).unwrap();
    assert!(process_one(&q.paths, "supervisor-test").await.unwrap());
    let processed = q.job();
    assert_eq!(
        processed.status, "awaiting_approval",
        "{}",
        processed.detail
    );
    assert!(processed.delivered_at.is_some());
    assert!(processed.acknowledged_at.is_some());
    assert!(processed.applied_at.is_none());
    assert_eq!(fs::read(&q.paths.config_path).unwrap(), config_before);
    assert_eq!(fs::read(q.paths.root.join("prd.json")).unwrap(), prd_before);
    let dir = q.attempt_dir();
    let context: SupervisorResponseContext =
        serde_json::from_slice(&fs::read(dir.join("context.json")).unwrap()).unwrap();
    assert_eq!(
        context.job.original.resolution.as_ref().unwrap().text,
        fixture::MESSAGE
    );
    let prompt = fs::read_to_string(dir.join("response-prompt.txt")).unwrap();
    assert_eq!(
        processed.prompt_digest.as_deref(),
        Some(dm::evidence_digest(prompt.as_bytes()).as_str())
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(dir.join("response.raw")).unwrap())
            .unwrap()["acknowledgement"],
        context.digest
    );
    let mut store = Store::open(&q.paths.root).unwrap();
    let approval = store
        .decision(processed.proposal_decision_id.as_deref().unwrap())
        .unwrap();
    store
        .answer_details(
            &approval.id,
            approval.version,
            &dm::AnswerInput {
                response_mode: Some(dm::AnswerMode::Structured),
                option: Some("apply".into()),
                text: "Apply precisely this preview; verification remains unverified".into(),
                apply_patch: true,
                ..Default::default()
            },
            "Human",
            &dm::policy(&q.paths.root).unwrap(),
        )
        .unwrap();
    // Reconcile approved effects without paying for another invocation.
    assert!(!process_one(&q.paths, "supervisor-test").await.unwrap());
    let applied = q.job();
    assert_eq!(applied.status, "applied", "{}", applied.detail);
    assert!(applied.applied_at.is_some());
    assert!(applied.configuration_applied);
    let graph = store.plan(&q.plan.id).unwrap().graph;
    let verification = graph["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "VERIFY")
        .unwrap();
    assert_eq!(verification["category"], "verification");
    assert_eq!(
        verification["acceptance_criteria"],
        json!([fixture::CRITERION])
    );
    assert_ne!(verification["state"], "merged");
    assert_ne!(verification["passes"], true);
    assert_eq!(
        fs::read(q.paths.root.join("source.txt")).unwrap(),
        source_before
    );
    assert_eq!(
        macc_core::load_canonical_config(&q.paths.config_path)
            .unwrap()
            .automation
            .coordinator
            .unwrap()
            .max_parallel,
        Some(2)
    );
    store.verify().unwrap();
}

#[tokio::test]
async fn spawn_failure_keeps_prompt_without_false_delivery() {
    let q = Queue::new();
    q.enqueue();
    let spec_path = q.paths.root.join(".macc/tools.d/fake.tool.yaml");
    let mut spec: serde_json::Value =
        serde_json::from_slice(&fs::read(&spec_path).unwrap()).unwrap();
    spec["performer"]["command"] = json!(q.paths.root.join("nonexistent-provider"));
    fs::write(spec_path, spec.to_string()).unwrap();
    assert!(process_one(&q.paths, "supervisor-test").await.unwrap());
    let job = q.job();
    assert_eq!(job.status, "failed");
    assert!(job.delivered_at.is_none());
    assert!(job.acknowledged_at.is_none());
    assert!(job.applied_at.is_none());
    assert!(q.attempt_dir().join("response-prompt.txt").exists());
    assert!(!q.attempt_dir().join("agent-status.json").exists());
    assert!(!q.received().exists());
}

#[tokio::test]
async fn malformed_response_retains_raw_and_real_delivery_but_no_ack_or_effects() {
    let q = Queue::new();
    q.enqueue();
    fs::write(q.paths.root.join(".macc/answer.json"), "{invalid response").unwrap();
    assert!(process_one(&q.paths, "supervisor-test").await.unwrap());
    let job = q.job();
    assert_eq!(job.status, "failed");
    assert!(job.delivered_at.is_some());
    assert!(job.acknowledged_at.is_none());
    assert!(job.applied_at.is_none());
    assert_eq!(
        fs::read_to_string(q.attempt_dir().join("response.raw")).unwrap(),
        "{invalid response"
    );
}

#[tokio::test]
async fn quota_defers_job_without_burning_attempt_and_shared_cooldown_prevents_next_call() {
    let q = Queue::new();
    q.enqueue();
    fs::write(
        q.paths.root.join(".macc/fake.sh"),
        format!(
            "#!/bin/sh\ncat > '{}'\nprintf 'FAKE_QUOTA_WAIT\\n' >&2\nexit 1\n",
            q.received().display()
        ),
    )
    .unwrap();
    assert!(process_one(&q.paths, "supervisor-test").await.unwrap());
    let job = q.job();
    assert_eq!(job.status, "queued", "{}", job.detail);
    assert_eq!(job.attempts, 0);
    assert!(job.owner.is_none());
    assert!(job.delivered_at.is_some());
    assert!(job.acknowledged_at.is_none());
    assert!(job.applied_at.is_none());
    let agent = Agent::resolve(
        &q.paths.root,
        &q.fixture.canonical,
        &SupervisorConfig::default(),
    )
    .unwrap();
    assert!(!quota::available(&q.paths, &agent).unwrap());
    let prompt_before = fs::read(q.received()).unwrap();
    assert!(!process_one(&q.paths, "supervisor-test").await.unwrap());
    assert_eq!(q.job(), job);
    assert_eq!(fs::read(q.received()).unwrap(), prompt_before);
}
