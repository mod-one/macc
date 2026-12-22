//! Invoke real queue/policy/effect code with a deterministic local provider process.
use super::*;

#[path = "queue_fixture.rs"]
mod fixture;
use fixture::Queue;

#[tokio::test]
async fn repaired_project_source_is_discovered_with_no_queued_jobs() {
    let mut q = Queue::new();
    q.fixture
        .canonical
        .automation
        .coordinator
        .as_mut()
        .unwrap()
        .prd_files = vec!["prd.json".into(), "repaired.json".into()];
    q.save_config();
    let original = q.enqueue_scope(dm::InstructionScope::Project);
    assert!(process_one(&q.paths, "supervisor-test").await.unwrap());
    let mut store = Store::open(&q.paths.root).unwrap();
    let job = q.job();
    assert_eq!(job.status, "awaiting_approval", "{}", job.detail);
    let child = store
        .decision(job.proposal_decision_id.as_deref().unwrap())
        .unwrap();
    store
        .answer_details(
            &child.id,
            child.version,
            &dm::AnswerInput {
                response_mode: Some(dm::AnswerMode::Structured),
                option: Some("apply".into()),
                text: "Retain this exact plan context".into(),
                ..Default::default()
            },
            "Human",
            &dm::policy(&q.paths.root).unwrap(),
        )
        .unwrap();
    store.reconcile_supervisor_responses().unwrap();
    assert!(store
        .supervisor_responses()
        .unwrap()
        .iter()
        .all(|job| job.status == "no_change"));
    assert_eq!(
        store.decision(&original.decision_id).unwrap().status,
        "awaiting_supervisor"
    );
    fs::write(
        q.paths.root.join("repaired.json"),
        br#"{"tasks":[{"id":"FUTURE","dependencies":[]}]}"#,
    )
    .unwrap();
    assert!(process_one(&q.paths, "supervisor-test").await.unwrap());
    let jobs = store.supervisor_responses().unwrap();
    assert_eq!(jobs.len(), 2);
    let recovered = jobs.iter().find(|job| job.id != original.id).unwrap();
    assert_eq!(
        store.plan(&recovered.plan_id).unwrap().source,
        "repaired.json"
    );
    assert!(recovered.delivered_at.is_some());
    assert!(recovered.acknowledged_at.is_some());
    assert_eq!(
        recovered.status, "awaiting_approval",
        "{}",
        recovered.detail
    );
}

#[tokio::test]
async fn live_row_tracks_a_real_response_process_without_a_repair_report() {
    let q = Queue::new();
    let job = q.enqueue();
    let _owner = macc_core::supervisor::instance::Owner::acquire(&q.paths.root).unwrap();
    let release = q.paths.root.join(".macc/release-provider");
    let script_path = q.paths.root.join(".macc/fake.sh");
    let script = fs::read_to_string(&script_path).unwrap();
    fs::write(
        &script_path,
        script.replace(
            "ack=$(",
            &format!(
                "while [ ! -f '{}' ]; do sleep 0.01; done\nack=$(",
                release.display()
            ),
        ),
    )
    .unwrap();
    let queued = macc_core::supervisor::live::load(&q.paths).unwrap();
    assert_eq!(queued.status, "queued");
    assert!(queued.visible(true));
    let observer = async {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(live) = macc_core::supervisor::live::load(&q.paths) {
                    if live.status == "analyzing" {
                        assert_eq!(live.job_id.as_deref(), Some(job.id.as_str()));
                        assert!(live.active);
                        assert_eq!(live.tool.as_deref(), Some("fake"));
                        assert!(live.spawned_at.is_some());
                        assert!(live.prompt_delivered_at.is_some());
                        assert!(live.last_heartbeat.is_some());
                        assert!(!q
                            .paths
                            .root
                            .join(".macc/log/supervisor/latest.json")
                            .exists());
                        let snapshot =
                            macc_core::runtime::RuntimeSnapshotBuilder::build(&q.paths).unwrap();
                        assert_eq!(
                            (
                                snapshot.queue.total,
                                snapshot.workers.len(),
                                snapshot.tasks.len()
                            ),
                            (1, 0, 1)
                        );
                        fs::write(&release, "continue").unwrap();
                        return;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("response process should become visible");
    };
    let (result, ()) = tokio::join!(process_one(&q.paths, "supervisor-test"), observer);
    assert!(result.unwrap());
}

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
            {"op":"add_task","task":{"id":"VERIFY","category":"verification","dependencies":["A"],"acceptance_criteria":[fixture::CRITERION],"blocked_on_external":{"reason":"Supported Windows environment is unavailable","clears_when":"A supported Windows environment is provisioned for verification"}}},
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
    assert!(!crate::commands::supervisor_runtime::tool_pool::available(&q.paths, &agent).unwrap());
    let prompt_before = fs::read(q.received()).unwrap();
    assert!(!process_one(&q.paths, "supervisor-test").await.unwrap());
    assert_eq!(q.job(), job);
    assert_eq!(fs::read(q.received()).unwrap(), prompt_before);
}

#[tokio::test]
async fn model_correction_replays_only_the_unacknowledged_answer_once() {
    let mut q = Queue::new();
    q.fixture
        .canonical
        .automation
        .supervisor
        .as_mut()
        .unwrap()
        .model = Some("old".into());
    q.save_config();
    q.enqueue();
    let script = q.paths.root.join(".macc/fake.sh");
    let working = fs::read(&script).unwrap();
    fs::write(
        &script,
        "#!/bin/sh\ncat >/dev/null\necho FAKE_MODEL_REJECTED >&2\nexit 1\n",
    )
    .unwrap();
    assert!(process_one(&q.paths, "supervisor-test").await.unwrap());
    let rejected = q.job();
    assert_eq!(rejected.status, "failed");
    assert!(
        rejected.detail.contains("FAKE_MODEL_REJECTED"),
        "{}",
        rejected.detail
    );
    fs::write(script, working).unwrap();
    assert!(!process_one(&q.paths, "supervisor-test").await.unwrap());
    assert_eq!(q.job(), rejected);
    // Exercise old E901 receipts using the current adapter's classification.
    let path = q.attempt_dir().join("tool-error.json");
    let mut receipt: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    receipt["canonical_class"] = json!("Unknown");
    receipt["error_code"] = json!("E901");
    fs::write(path, receipt.to_string()).unwrap();
    q.fixture
        .canonical
        .automation
        .supervisor
        .as_mut()
        .unwrap()
        .model = Some("new".into());
    q.save_config();
    assert!(process_one(&q.paths, "supervisor-test").await.unwrap());
    let replayed = q.job();
    assert_eq!(replayed.id, rejected.id);
    assert_eq!(replayed.answer_version, rejected.answer_version);
    assert_eq!(replayed.attempts, 1);
    assert!(replayed.acknowledged_at.is_some(), "{}", replayed.detail);
    assert!(fs::read_to_string(q.received())
        .unwrap()
        .contains("Report verification as deferred"));
    assert!(!process_one(&q.paths, "supervisor-test").await.unwrap());
}
