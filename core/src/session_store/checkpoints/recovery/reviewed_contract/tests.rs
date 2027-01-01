use super::super::*;
use crate::coordinator::decisions as dm;
use crate::coordinator_storage::{CoordinatorStorage, CoordinatorStoragePaths, SqliteStorage};

#[path = "lineage_tests.rs"]
mod lineage_tests;
#[path = "project_tests.rs"]
mod project_tests;

struct Fixture {
    root: tempfile::TempDir,
    worker: std::path::PathBuf,
    checkpoint: Checkpoint,
    store: dm::Store,
    plan: dm::Plan,
    response: dm::SupervisorResponseContext,
}

impl Fixture {
    fn new() -> Self {
        Self::with_instruction(false)
    }

    fn with_instruction(instruction: bool) -> Self {
        let mut fixture = Self::prepared(instruction);
        fixture.propose_replan();
        fixture
    }

    fn prepared(instruction: bool) -> Self {
        Self::prepared_order(instruction, false)
    }

    fn prepared_order(instruction: bool, ask_before_finish: bool) -> Self {
        Self::prepared_scope(instruction, ask_before_finish, dm::InstructionScope::Task)
    }

    fn prepared_scope(
        instruction: bool,
        ask_before_finish: bool,
        scope: dm::InstructionScope,
    ) -> Self {
        Self::prepared_queue(instruction, ask_before_finish, scope, false)
    }

    fn prepared_queue(
        instruction: bool,
        ask_before_finish: bool,
        scope: dm::InstructionScope,
        future: bool,
    ) -> Self {
        Self::with_source(instruction, ask_before_finish, scope, future, None)
    }

    fn with_source(
        instruction: bool,
        ask_before_finish: bool,
        scope: dm::InstructionScope,
        future: bool,
        owner: Option<&dm::OwnerQuestion>,
    ) -> Self {
        Self::with_candidate(
            instruction,
            ask_before_finish,
            scope,
            future,
            owner,
            |_| {},
            |_, _| {},
        )
    }

    fn with_candidate(
        instruction: bool,
        ask_before_finish: bool,
        scope: dm::InstructionScope,
        future: bool,
        owner: Option<&dm::OwnerQuestion>,
        edit_graph: impl FnOnce(&mut Value),
        candidate: impl FnOnce(&Path, &Path),
    ) -> Self {
        Self::with_phase(
            instruction,
            ask_before_finish,
            scope,
            future,
            owner.map(|q| (q, "dev")),
            edit_graph,
            candidate,
        )
    }

    fn with_phase(
        instruction: bool,
        ask_before_finish: bool,
        scope: dm::InstructionScope,
        future: bool,
        owner: Option<(&dm::OwnerQuestion, &str)>,
        edit_graph: impl FnOnce(&mut Value),
        candidate: impl FnOnce(&Path, &Path),
    ) -> Self {
        let phase = owner.map_or("fix", |(_, phase)| phase);
        let owner = owner.map(|(q, _)| q);
        let (root, id, _) = super::super::tests::setup_with_prd(|graph| {
            edit_graph(graph);
            if phase == "dev" {
                graph["tasks"][0]["device_phase"] =
                    json!({"mode":"session","platform":"android","covers":["B"]});
            }
        });
        let paths = crate::ProjectPaths::from_root(root.path());
        let mut config = crate::load_canonical_config(&paths.config_path).unwrap();
        let cfg = config
            .automation
            .coordinator
            .get_or_insert_with(Default::default);
        cfg.decisions = Some(dm::Policy {
            enabled: true,
            ..Default::default()
        });
        cfg.reference_branch = Some("main".into());
        cfg.prd_file = Some("prd.json".into());
        if future {
            std::fs::write(
                root.path().join("future.json"),
                br#"{"tasks":[{"id":"FUTURE"}]}"#,
            )
            .unwrap();
            cfg.prd_files = vec!["prd.json".into(), "future.json".into()];
        }
        crate::save_canonical_config(&paths, &config).unwrap();
        let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let mut snapshot = storage.load_snapshot().unwrap();
        let mut store = dm::Store::open(root.path()).unwrap();
        let plan = store
            .ensure_plan(
                root.path(),
                Path::new("prd.json"),
                "main",
                &snapshot.registry,
            )
            .unwrap();
        let preview = reconcile(root.path(), &id, None).unwrap();
        reconcile(root.path(), &id, preview["current_sha256"].as_str()).unwrap();
        let worker = root.path().join(".macc/worktree/worker-01");
        candidate(root.path(), &worker);
        let spec = json!({"id":"future-tool","performer":{"command":"fake","session":{"enabled":true,"scope":"task_role_tool","create":{"command":"fake","args":["new","{session_id}"]}}}});
        let request = ContextRequest {
            identity: crate::coordinator::session_identity::identity(
                root.path(),
                &worker,
                "A",
                "performer",
                "future-tool",
                &spec,
                &crate::coordinator::session_identity::SessionRouting {
                    tier: "".into(),
                    mode: "auto".into(),
                },
            )
            .unwrap(),
            phase: phase.into(),
        };
        let prepared = prepare(root.path(), &request).unwrap();
        let lease = if ask_before_finish {
            acquire(
                root.path(),
                &AcquireRequest {
                    identity: request.identity.clone(),
                    request_id: "pending-invocation".into(),
                    owner_pid: std::process::id().into(),
                    preferred_provider_id: None,
                    generate_provider_id: false,
                    checkpoint_id: prepared.checkpoint_id.clone(),
                },
            )
            .unwrap()
        } else {
            super::super::super::tests::claim(root.path(), &request, &prepared)
        };
        std::fs::write(worker.join("code.txt"), "staged retained correction").unwrap();
        assert!(
            crate::git::run_git_output_mapped(&worker, &["add", "code.txt"], "fixture")
                .unwrap()
                .status
                .success()
        );
        std::fs::write(worker.join("code.txt"), "unfinished retained correction").unwrap();
        std::fs::write(worker.join("evidence.txt"), "retained untracked evidence").unwrap();
        let p = dm::policy(root.path()).unwrap();
        let pending = ask_before_finish.then(|| store.submit(&plan, serde_json::from_value(json!({
            "idempotency_key":"retained-contract", "task_id":"A","risk":"critical", "kind":"decision",
            "question":"Which implementation contract should be used?", "investigated":["Read the retained correction"],
            "recommendation":"Retain work while reconciling its contract"
        })).unwrap(), "worker", "agent", &p).unwrap());
        if pending.is_some() {
            assert!(dm::checkpoint_binding(root.path(), "A")
                .unwrap_err()
                .to_string()
                .contains("DM_PENDING"));
            assert!(lease.provider_session_id.is_none());
            bind(
                root.path(),
                &lease.key,
                "provider-created-during-invocation",
            )
            .unwrap();
            assert!(bind(root.path(), &lease.key, "different-provider").is_err());
            let mut foreign = lease.key.clone();
            foreign.generation += 1;
            assert!(bind(root.path(), &foreign, "foreign").is_err());
        }
        let checkpoint = finish(
            root.path(),
            &FinishRequest {
                key: lease.key.clone(),
                phase: phase.into(),
                result: "interrupted".into(),
                acknowledged: ask_before_finish,
            },
        )
        .unwrap();
        if ask_before_finish {
            assert_eq!(checkpoint.validation["capture"]["resume_required"], true);
            assert!(checkpoint.changed_files.iter().any(|p| p == "evidence.txt"));
            assert!(checkpoint.validation["capture"]["resume_reason"]
                .as_str()
                .unwrap()
                .contains("DM_PENDING"));
        }
        release(root.path(), &lease.key, ask_before_finish).unwrap();
        if ask_before_finish {
            let (db, _) = db::active(root.path()).unwrap();
            let status: String = db
                .query_row(
                    "SELECT status FROM logical_sessions WHERE id=?1",
                    [&lease.key.session_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status, "available");
        }
        // The stopped run is part of the task revision seen by the supervisor.
        snapshot
            .registry
            .extra
            .insert("decision_plan_id".into(), json!(plan.id));
        let task = &mut snapshot.registry.tasks[0];
        task.task_runtime.run_id = Some("stopped".into());
        task.task_runtime.coordinator_epoch = Some(7);
        task.tool = Some("future-tool".into());
        task.task_runtime.current_phase = Some(phase.into());
        if instruction {
            task.task_runtime.set_last_error_details(
                "E904",
                "precondition",
                "Required environment unavailable; work retained",
            );
            task.task_runtime.claim_id = Some("retained-invocation".into());
            assert!(!task.task_runtime.extra.contains_key("decision_wait"));
            storage.save_snapshot(&snapshot).unwrap();
            let d = dm::submit_unblock_instruction_scoped(
                root.path(),
                "A",
                "Revise the implementation notes; preserve the correction and revalidate it",
                "Current environment observation",
                scope,
            )
            .unwrap();
            assert_eq!(d.status, "awaiting_supervisor");
            assert_eq!(d.resolution.as_ref().unwrap().instruction_scope, scope);
            assert!(!storage.load_snapshot().unwrap().registry.tasks[0]
                .task_runtime
                .extra
                .contains_key("decision_wait"));
        } else {
            let d = if let Some(q) = owner {
                let rt = &mut task.task_runtime;
                if phase == "fix" {
                    rt.set_last_error_details("E903", "precondition", "Missing product rule");
                    rt.completion_kind = Some("precondition_unmet".into());
                    rt.unmet_preconditions = vec!["Missing product rule".into()];
                } else {
                    rt.set_last_error_details("E902", "performer", "Acceptance incomplete");
                    rt.completion_kind = Some("error_with_changes".into());
                    rt.current_phase = None;
                }
                rt.claim_id = Some("retained-dev".into());
                let mut binding = checkpoint.decision_context.clone().unwrap();
                binding["attempt_id"] = json!("retained-dev");
                binding["phase"] = json!(phase);
                rt.extra.insert("decision_context".into(), binding);
                q.submit(
                    root.path(),
                    &dm::digest(&dm::task_contract(&plan.graph["tasks"][0])),
                )
                .unwrap()
            } else {
                pending.unwrap_or_else(|| store.submit(&plan, serde_json::from_value(json!({
            "idempotency_key":"retained-contract", "task_id":"A","risk":"high", "kind":"decision",
            "question":"Which implementation contract should be used?", "investigated":["Read the retained correction"],
            "recommendation":"Retain work while reconciling its contract"
        })).unwrap(), "worker", "agent", &p).unwrap())
            };
            store
            .answer_details(
                &d.id,
                d.version,
                &dm::AnswerInput {
                    instruction_scope: scope,
                    text:
                        "Revise the implementation notes; preserve the correction and revalidate it"
                            .into(),
                    ..Default::default()
                },
                "Human",
                &p,
            )
            .unwrap();
            if owner.is_none() {
                dm::pending_for_task(root.path(), "A")
                    .unwrap()
                    .unwrap()
                    .apply(&mut task.task_runtime);
            }
            storage.save_snapshot(&snapshot).unwrap();
        }
        let response = store
            .claim_supervisor_response("supervisor")
            .unwrap()
            .unwrap();
        store
            .record_supervisor_delivery(&response.job.id, "supervisor", "exact-prompt")
            .unwrap();
        Self {
            root,
            worker,
            checkpoint,
            store,
            plan,
            response,
        }
    }

    fn claim_response(&mut self) {
        self.response = self
            .store
            .claim_supervisor_response("supervisor")
            .unwrap()
            .unwrap();
        self.store
            .record_supervisor_delivery(&self.response.job.id, "supervisor", "exact-prompt")
            .unwrap();
    }

    fn propose_replan(&mut self) {
        let response = &self.response;
        let plan = &self.plan;
        let proposal = dm::SupervisorResponseProposal {
            classification: None,
            verification: None,
            acknowledgement: response.digest.clone(),
            interpretation: "Revised notes retain qualification obligations".into(),
            action: dm::SupervisorResponseAction::Replan,
            configuration: None,
            deferred_verifications: vec![],
            clarification: None,
            patch: Some(dm::Patch {
                plan_id: plan.id.clone(),
                base_graph_version: plan.graph_version,
                idempotency_key: response.job.id.clone(),
                reason: "Reviewed correction contract".into(),
                decision_refs: vec![],
                metadata_changes: Default::default(),
                operations: vec![dm::Operation::UpdateTask {
                    task_id: "A".into(),
                    changes: std::collections::BTreeMap::from([
                        if response.job.original.is_owner_question() {
                            (
                                "acceptance_criteria".into(),
                                json!([{"id":"AC1","text":"Validate"},"Verify retention and sender veto"]),
                            )
                        } else {
                            ("notes".into(),json!("Use the current setup, keep supported-environment validation outstanding"))
                        },
                    ]),
                }],
            }),
        };
        self.store
            .complete_supervisor_response(&response.job.id, "supervisor", &proposal)
            .unwrap();
        let job = self
            .store
            .supervisor_responses()
            .unwrap()
            .into_iter()
            .find(|job| job.id == response.job.id)
            .unwrap();
        assert_eq!(job.status, "awaiting_approval", "{}", job.detail);
    }

    fn approve(&mut self) {
        let job = self
            .store
            .supervisor_responses()
            .unwrap()
            .into_iter()
            .find(|job| job.id == self.response.job.id)
            .unwrap();
        let child = self
            .store
            .decision(job.proposal_decision_id.as_deref().unwrap())
            .unwrap();
        self.store
            .answer_details(
                &child.id,
                child.version,
                &dm::AnswerInput {
                    response_mode: Some(dm::AnswerMode::Structured),
                    option: Some("apply".into()),
                    text: "Apply this precise contract revision".into(),
                    apply_patch: true,
                    ..Default::default()
                },
                "Human",
                &dm::policy(self.root.path()).unwrap(),
            )
            .unwrap();
        self.store.reconcile_supervisor_responses().unwrap();
        let job = self
            .store
            .supervisor_responses()
            .unwrap()
            .into_iter()
            .find(|job| job.id == self.response.job.id)
            .unwrap();
        assert_eq!(job.status, "applied", "{}", job.detail);
    }

    fn storage(&self) -> SqliteStorage {
        SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(
            &crate::ProjectPaths::from_root(self.root.path()),
        ))
    }

    fn rows(&self) -> Vec<(String, String, String)> {
        let (db, _) = db::active(self.root.path()).unwrap();
        let mut q = db
            .prepare("SELECT id,content_json,validation_state FROM task_checkpoints ORDER BY rowid")
            .unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
    }
}

#[test]
fn approved_supervised_contract_resumes_retained_fix_without_accepting_work() {
    assert_retained_fix_resumes(Fixture::new());
}

#[test]
fn pending_decision_preserves_final_work_before_supervised_replan_and_resume() {
    let mut fixture = Fixture::prepared_order(false, true);
    fixture.propose_replan();
    assert_retained_fix_resumes(fixture);
}

#[test]
fn approved_project_instruction_preserves_the_pending_workers_final_checkpoint() {
    let mut fixture = Fixture::prepared_scope(false, true, dm::InstructionScope::Project);
    fixture.propose_replan();
    assert_retained_fix_resumes(fixture);
}

#[test]
fn applied_plan_needs_observed_worker_and_fresh_context_acknowledgement() {
    let mut fixture = Fixture::prepared_order(false, true);
    fixture.propose_replan();
    fixture.approve();
    let root = fixture.root.path();
    let mut snapshot = fixture.storage().load_snapshot().unwrap();
    dm::sync(root, &root.join("prd.json"), &mut snapshot.registry).unwrap();
    fixture.storage().save_snapshot(&snapshot).unwrap();
    let plan = fixture.store.plan(&fixture.plan.id).unwrap();
    let policy = dm::policy(root).unwrap();
    let (context, _) = dm::prepare_context(root, "A", "fix", &fixture.worker, "resumed-worker")
        .unwrap()
        .unwrap();
    fixture
        .store
        .issued(
            &plan.id,
            "resumed-worker",
            "fix",
            &context.render(),
            &policy,
        )
        .unwrap();
    dm::refresh_supervised_resume(root).unwrap();
    let progress = || {
        fixture
            .store
            .supervisor_responses()
            .unwrap()
            .into_iter()
            .find(|job| job.id == fixture.response.job.id)
            .unwrap()
            .resume
            .into_iter()
            .find(|r| r.task_id == "A")
            .unwrap()
    };
    assert_eq!(
        progress().status,
        "ready",
        "issued prompt alone is not a running worker"
    );
    let db = fixture.storage();
    let mut snapshot = db.load_snapshot().unwrap();
    let task = snapshot.registry.find_task_mut("A").unwrap();
    task.state = "changes_requested".into();
    task.task_runtime
        .start_phase("fix", &chrono::Utc::now().to_rfc3339());
    // A native attempt is independent of the retained dev claim.
    db.save_snapshot(&snapshot).unwrap();
    let mut run = crate::coordinator_storage::CoordinatorRun {
        run_id: "native-run".into(),
        epoch: 7,
        pid: std::process::id().into(),
        hostname: "test".into(),
        started_at: chrono::Utc::now().to_rfc3339(),
        last_tick_at: None,
        stopped_at: None,
        status: "running".into(),
        version: "test".into(),
        stop_reason: None,
    };
    db.upsert_coordinator_run(&run).unwrap();
    dm::refresh_supervised_resume(root).unwrap();
    assert_eq!(progress().status, "ready");
    for (seq, run_id, epoch, phase, attempt) in [
        (1, "old", 7, "fix", "resumed-worker"),
        (2, "native-run", 6, "fix", "resumed-worker"),
        (3, "native-run", 7, "review", "resumed-worker"),
        (4, "native-run", 7, "fix", "other"),
        (5, "native-run", 7, "fix", "resumed-worker"),
    ] {
        db.append_event(&serde_json::json!({
            "event_id":format!("dispatch-{seq}"), "seq":seq,
            "type":"phase_dispatched", "source":"coordinator:native",
            "ts":chrono::Utc::now().to_rfc3339(), "status":"started",
            "task_id":"A", "phase":phase, "run_id":run_id,
            "coordinator_epoch":epoch, "payload":{"attempt_id":attempt}
        }))
        .unwrap();
        dm::refresh_supervised_resume(root).unwrap();
        if seq < 5 {
            assert_eq!(progress().status, "ready");
        }
    }
    assert_eq!(progress().status, "worker_started");
    assert!(progress().worker_started_at.is_some());
    assert!(progress().acknowledged_at.is_none());
    run.status = "blocked".into();
    db.upsert_coordinator_run(&run).unwrap();
    fixture
        .store
        .complete(
            &plan.id,
            "resumed-worker",
            "fix",
            &format!("MACC_DECISION_ACK: {}", context.context_digest),
            &policy,
        )
        .unwrap();
    dm::refresh_supervised_resume(root).unwrap();
    let progress = fixture
        .store
        .supervisor_responses()
        .unwrap()
        .into_iter()
        .find(|job| job.id == fixture.response.job.id)
        .unwrap()
        .resume
        .into_iter()
        .find(|r| r.task_id == "A")
        .unwrap();
    assert_eq!(progress.status, "context_acknowledged");
    assert!(progress.acknowledged_at.is_some());
    assert_ne!(
        fixture.storage().load_snapshot().unwrap().registry.tasks[0].state,
        "merged"
    );
}

fn assert_retained_fix_resumes(mut fixture: Fixture) {
    fixture.approve();
    assert_applied_retained_fix_resumes(fixture);
}

fn assert_applied_retained_fix_resumes(fixture: Fixture) {
    let root = fixture.root.path();
    dm::refresh_supervised_resume(root).unwrap();
    let response = fixture
        .store
        .supervisor_responses()
        .unwrap()
        .into_iter()
        .find(|job| job.id == fixture.response.job.id)
        .unwrap();
    let progress = response
        .resume
        .iter()
        .find(|item| item.task_id == "A")
        .unwrap();
    assert_eq!(progress.status, "ready");
    assert!(progress.worker_started_at.is_none());
    assert!(progress.acknowledged_at.is_none());
    let before = git_state::snapshot_for(&fixture.worker, None).unwrap();
    let rows = fixture.rows();
    preview_decision_context(root, "A").unwrap();
    assert_eq!(
        fixture.rows(),
        rows,
        "preview must not publish the reviewed transition"
    );
    let mut snapshot = fixture.storage().load_snapshot().unwrap();
    if fixture
        .response
        .job
        .original
        .request
        .idempotency_key
        .starts_with("unblock-instruction:")
    {
        let task = snapshot.registry.find_task("A").unwrap();
        assert_eq!(task.state, "blocked");
        assert_eq!(task.task_runtime.last_error_code.as_deref(), Some("E904"));
        assert!(!task.task_runtime.extra.contains_key("decision_wait"));
        assert!(!task
            .task_runtime
            .last_error_message
            .as_deref()
            .unwrap()
            .contains("DM_STALE"));
    }
    dm::sync(root, &root.join("prd.json"), &mut snapshot.registry).unwrap();
    let task = snapshot.registry.find_task("A").unwrap();
    assert_eq!(task.state, "changes_requested", "{:?}", task.task_runtime);
    assert_eq!(task.task_runtime.current_phase.as_deref(), Some("fix"));
    assert_eq!(task.worktree_path(), fixture.worker.to_str());
    assert!(task.task_runtime.last_error_code.is_none());
    let after = git_state::snapshot_for(&fixture.worker, None).unwrap();
    assert_eq!(before.digest, after.digest);
    assert_eq!(before.content_digest, after.content_digest);
    let (db, a) = db::active(root).unwrap();
    let current = latest(&db, &a.project_id, "A", "performer")
        .unwrap()
        .unwrap();
    assert_ne!(current.id, fixture.checkpoint.id);
    assert_eq!(current.phase, "fix");
    assert_eq!(
        current.reason,
        "reviewed_supervisor_contract_reconciliation"
    );
    assert_eq!(
        current.decision_context.as_ref().unwrap()["graph_version"],
        fixture.plan.graph_version + 1
    );
    assert_eq!(
        serde_json::to_value(load(&db, &fixture.checkpoint.id).unwrap()).unwrap(),
        serde_json::to_value(&fixture.checkpoint).unwrap()
    );
    let receipt:String = db.query_row("SELECT payload_json FROM session_events WHERE event_type='checkpoint_reconciled' ORDER BY rowid DESC LIMIT 1",[],|r|r.get(0)).unwrap();
    assert!(receipt.contains(&fixture.response.job.id));
    assert_eq!(
        std::fs::read_to_string(fixture.worker.join("evidence.txt")).unwrap(),
        "retained untracked evidence"
    );
}

#[test]
fn stopped_supervisor_instruction_resumes_without_an_observed_pending_wait() {
    assert_retained_fix_resumes(Fixture::with_instruction(true));
}

#[test]
fn applied_instruction_cannot_resume_a_different_claim_or_new_failure() {
    for changed_claim in [true, false] {
        let mut fixture = Fixture::with_instruction(true);
        fixture.approve();
        let mut snapshot = fixture.storage().load_snapshot().unwrap();
        let task = &mut snapshot.registry.tasks[0];
        if changed_claim {
            task.task_runtime.claim_id = Some("later-invocation".into());
        } else {
            task.task_runtime
                .set_last_error_details("E101", "runner", "New unrelated failure");
        }
        fixture.storage().save_snapshot(&snapshot).unwrap();
        let rows = fixture.rows();
        let before = git_state::snapshot_for(&fixture.worker, None).unwrap();
        dm::sync(
            fixture.root.path(),
            &fixture.root.path().join("prd.json"),
            &mut snapshot.registry,
        )
        .unwrap();
        let task = snapshot.registry.find_task("A").unwrap();
        assert_eq!(task.state, "blocked");
        assert!(!task.task_runtime.extra.contains_key("decision_wait"));
        assert_eq!(fixture.rows(), rows);
        let after = git_state::snapshot_for(&fixture.worker, None).unwrap();
        assert_eq!(before.digest, after.digest);
        assert_eq!(before.content_digest, after.content_digest);
    }
}

#[test]
fn unapproved_contract_does_not_refresh_or_publish_a_checkpoint() {
    let fixture = Fixture::new();
    let rows = fixture.rows();
    assert!(ensure_decision_context_ready(fixture.root.path(), "A").is_err());
    assert_eq!(fixture.rows(), rows);
}

#[test]
fn newer_contract_is_not_covered_by_an_old_supervisor_approval() {
    let mut fixture = Fixture::new();
    fixture.approve();
    let root = fixture.root.path();
    let plan = fixture.store.plan(&fixture.plan.id).unwrap();
    let registry = fixture.storage().load_snapshot().unwrap().registry;
    fixture
        .store
        .apply_patch(
            &plan.id,
            &dm::Patch {
                plan_id: plan.id.clone(),
                base_graph_version: plan.graph_version,
                idempotency_key: "later-contract".into(),
                reason: "Separately reviewed later contract".into(),
                decision_refs: vec![],
                metadata_changes: Default::default(),
                operations: vec![dm::Operation::UpdateTask {
                    task_id: "A".into(),
                    changes: std::collections::BTreeMap::from([(
                        "notes".into(),
                        json!("Different later contract"),
                    )]),
                }],
            },
            &registry,
            "Human",
        )
        .unwrap();
    fixture.store.project(root).unwrap();
    let rows = fixture.rows();
    assert!(ensure_decision_context_ready(root, "A").is_err());
    assert_eq!(fixture.rows(), rows);
}

#[test]
fn authorized_contract_does_not_accept_post_checkpoint_worker_edits() {
    let mut fixture = Fixture::new();
    let stopped = fixture.storage().load_snapshot().unwrap();
    fixture.approve();
    std::fs::write(fixture.worker.join("evidence.txt"), "later operator edit").unwrap();
    let rows = fixture.rows();
    let error = ensure_decision_context_ready(fixture.root.path(), "A").unwrap_err();
    assert!(
        matches!(error, crate::MaccError::CheckpointWorktreeReview { .. }),
        "{error}"
    );
    dm::refresh_supervised_resume(fixture.root.path()).unwrap();
    let response = fixture
        .store
        .supervisor_responses()
        .unwrap()
        .into_iter()
        .find(|job| job.id == fixture.response.job.id)
        .unwrap();
    let progress = response
        .resume
        .iter()
        .find(|item| item.task_id == "A")
        .unwrap();
    assert_eq!(progress.status, "needs_review");
    assert!(progress.blocks_launch);
    assert!(progress
        .reason
        .as_deref()
        .unwrap()
        .contains("Contract revision authorized: true"));
    let db = fixture.storage();
    db.upsert_coordinator_run(&crate::coordinator_storage::CoordinatorRun {
        run_id: "stopped".into(),
        epoch: 7,
        pid: 1,
        hostname: "test".into(),
        started_at: "2026-12-01T10:00:00Z".into(),
        last_tick_at: None,
        stopped_at: Some("2026-12-01T11:00:00Z".into()),
        status: "blocked".into(),
        version: "test".into(),
        stop_reason: Some("Original stop".into()),
    })
    .unwrap();
    let paths = crate::ProjectPaths::from_root(fixture.root.path());
    let blocker = |registry: &crate::coordinator::model::TaskRegistry| {
        crate::service::run_summary::load_project_run_summary(&paths, &db, registry)
            .unwrap()
            .unwrap()
            .resume_blocker
    };
    // B has not been synchronized yet. It must still be able to launch.
    let displayed = blocker(&stopped.registry).unwrap();
    assert_eq!(displayed.job_id, response.id);
    assert_eq!(displayed.impact, dm::ResumeImpact::Worker);
    assert!(displayed.needs_review);
    let impact = |item: &dm::ResponseResume| item.review_impact(&paths.root, &response.id);
    assert_eq!(impact(progress).unwrap(), dm::ResumeImpact::Worker);
    let mut stale = progress.clone();
    stale.review_sha256 = Some("different".into());
    assert!(impact(&stale).is_err());
    let mut stale = progress.clone();
    stale.origin_claim_id = Some("different".into());
    assert!(impact(&stale).is_err());
    assert!(progress
        .review_impact(&paths.root, "other-response")
        .is_err());
    let (checkpoint, digest) = progress.review_binding().unwrap();
    let diff =
        crate::session_store::checkpoints::review::diff(&paths.root, checkpoint, digest).unwrap();
    assert!(diff.contains("evidence.txt"));
    let mut other = stopped.registry.clone();
    other
        .extra
        .insert("decision_plan_id".into(), json!("other-plan"));
    assert!(blocker(&other).is_none());
    for field in ["run", "epoch", "claim"] {
        let mut other = stopped.registry.clone();
        let rt = &mut other.tasks[0].task_runtime;
        match field {
            "run" => rt.run_id = Some("later".into()),
            "epoch" => rt.coordinator_epoch = Some(8),
            _ => rt.claim_id = Some("new-attempt".into()),
        }
        assert!(blocker(&other).is_none(), "{field}");
    }
    dm::check_applied_response_launch(fixture.root.path()).unwrap();
    // Once B is delivered only A remains. Preserve the typed review prompt.
    let mut snapshot = fixture.storage().load_snapshot().unwrap();
    snapshot
        .registry
        .tasks
        .push(crate::coordinator::model::Task {
            id: "B".into(),
            state: "merged".into(),
            ..Default::default()
        });
    fixture.storage().save_snapshot(&snapshot).unwrap();
    assert_eq!(
        blocker(&snapshot.registry).unwrap().impact,
        dm::ResumeImpact::Coordinator
    );
    assert!(matches!(
        dm::check_supervised_resume(fixture.root.path(), &fixture.plan.id),
        Err(crate::MaccError::CheckpointWorktreeReview { .. })
    ));
    assert!(matches!(
        dm::check_applied_response_launch(fixture.root.path()),
        Err(crate::MaccError::CheckpointWorktreeReview { .. })
    ));
    assert_eq!(impact(progress).unwrap(), dm::ResumeImpact::Coordinator);
    std::fs::write(fixture.worker.join("evidence.txt"), "changed after preview").unwrap();
    assert!(reconcile(&paths.root, checkpoint, Some(digest)).is_err());
    std::fs::write(fixture.worker.join("evidence.txt"), "later operator edit").unwrap();
    assert_eq!(fixture.rows(), rows);
    assert_eq!(
        std::fs::read_to_string(fixture.worker.join("evidence.txt")).unwrap(),
        "later operator edit"
    );
}

#[path = "restart_tests.rs"]
mod restart_tests;

fn keep_question() -> dm::OwnerQuestion {
    dm::OwnerQuestion {
        task_id: "A".into(),
        topic: "keep".into(),
        question: "Who may keep a message?".into(),
        context: "Retention scope missing".into(),
        investigated: vec!["Read the contract".into()],
        recommendation: "Confirm participant scope".into(),
    }
}

#[test]
fn applied_owner_replan_resumes_retained_fix_precondition() {
    let mut f = Fixture::with_phase(
        false,
        false,
        dm::InstructionScope::Task,
        false,
        Some((&keep_question(), "fix")),
        |_| {},
        |_, _| {},
    );
    f.propose_replan();
    assert_retained_fix_resumes(f);
}

#[test]
fn applied_owner_replan_recovers_stopped_device_dev_and_keeps_all_evidence() {
    let question = keep_question();
    let mut f = Fixture::with_source(
        false,
        false,
        dm::InstructionScope::Task,
        false,
        Some(&question),
    );
    let before = git_state::snapshot(&f.worker).unwrap();
    f.propose_replan();
    f.approve();
    let root = f.root.path();
    dm::check_supervised_resume(root, &f.plan.id).unwrap();
    let plan = f.store.plan(&f.plan.id).unwrap();
    let mut snapshot = f.storage().load_snapshot().unwrap();
    let task = snapshot.registry.find_task("A").unwrap();
    let answer = f.store.retained_owner_answer(&plan, task).unwrap().unwrap();
    let mut foreign = task.clone();
    foreign.task_runtime.claim_id = Some("new-attempt".into());
    assert!(f
        .store
        .retained_owner_answer(&plan, &foreign)
        .unwrap()
        .is_none());
    let current = dm::digest(&dm::task_contract(&plan.graph["tasks"][0]));
    assert_eq!(question.submit(root, &current).unwrap().id, answer.id);
    assert!(dm::pending_for_task(root, "A").unwrap().is_none());
    dm::sync(root, &root.join("prd.json"), &mut snapshot.registry).unwrap();
    let task = snapshot.registry.find_task("A").unwrap();
    assert_eq!(task.state, "todo", "{:?}", task.task_runtime);
    assert_eq!(task.current_phase(), "dev");
    assert_eq!(task.worktree_path(), f.worker.to_str());
    assert_eq!(
        before.digest,
        git_state::snapshot(&f.worker).unwrap().digest
    );
    let (db, a) = db::active(root).unwrap();
    let current = latest(&db, &a.project_id, "A", "performer")
        .unwrap()
        .unwrap();
    assert_ne!(current.id, f.checkpoint.id);
    assert_eq!(
        current.reason,
        "reviewed_supervisor_contract_reconciliation"
    );
    assert_eq!(current.phase, "dev");
    // The following dispatch checks generated-file ownership again.
    crate::coordinator::helpers::write_worktree_prd_for_task(
        &root.join("prd.json"),
        "A",
        &f.worker,
    )
    .unwrap();
    super::super::super::verify_launch(root, "A", "dev", &f.worker).unwrap();
    let (prd, hashes) = git_state::task_sources(&f.worker, "A").unwrap();
    assert_eq!(current.source_hashes, hashes);
    assert_eq!(prd["android_validation"], true);
    assert_eq!(
        prd["validation_contracts"]["A"]["acceptance_criteria"][1],
        "Verify retention and sender veto"
    );
    assert_eq!(
        prd["validation_contracts"]["B"]["acceptance_criteria"][0],
        "Isolated"
    );
    f.storage().save_snapshot(&snapshot).unwrap();
    let rows = f.rows();
    dm::sync(root, &root.join("prd.json"), &mut snapshot.registry).unwrap();
    assert_eq!(f.rows(), rows);
}
