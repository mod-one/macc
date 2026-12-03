use super::super::*;
use crate::coordinator::decisions as dm;
use crate::coordinator_storage::{CoordinatorStorage, CoordinatorStoragePaths, SqliteStorage};

#[path = "lineage_tests.rs"]
mod lineage_tests;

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
        let (root, id, _) = super::super::tests::setup();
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
            phase: "fix".into(),
        };
        let prepared = prepare(root.path(), &request).unwrap();
        let lease = super::super::super::tests::claim(root.path(), &request, &prepared);
        std::fs::write(worker.join("code.txt"), "staged retained correction").unwrap();
        assert!(
            crate::git::run_git_output_mapped(&worker, &["add", "code.txt"], "fixture")
                .unwrap()
                .status
                .success()
        );
        std::fs::write(worker.join("code.txt"), "unfinished retained correction").unwrap();
        std::fs::write(worker.join("evidence.txt"), "retained untracked evidence").unwrap();
        let checkpoint = finish(
            root.path(),
            &FinishRequest {
                key: lease.key.clone(),
                phase: "fix".into(),
                result: "interrupted".into(),
                acknowledged: false,
            },
        )
        .unwrap();
        release(root.path(), &lease.key, false).unwrap();
        let p = dm::policy(root.path()).unwrap();
        let task = &mut snapshot.registry.tasks[0];
        task.tool = Some("future-tool".into());
        task.task_runtime.current_phase = Some("fix".into());
        if instruction {
            task.task_runtime.set_last_error_details(
                "E904",
                "precondition",
                "Required environment unavailable; work retained",
            );
            task.task_runtime.claim_id = Some("retained-invocation".into());
            assert!(!task.task_runtime.extra.contains_key("decision_wait"));
            storage.save_snapshot(&snapshot).unwrap();
            let d = dm::submit_unblock_instruction(
                root.path(),
                "A",
                "Revise the implementation notes; preserve the correction and revalidate it",
                "Current environment observation",
            )
            .unwrap();
            assert_eq!(d.status, "awaiting_supervisor");
            assert!(!storage.load_snapshot().unwrap().registry.tasks[0]
                .task_runtime
                .extra
                .contains_key("decision_wait"));
        } else {
            let d = store.submit(&plan, serde_json::from_value(json!({
            "idempotency_key":"retained-contract", "task_id":"A","risk":"high", "kind":"decision",
            "question":"Which implementation contract should be used?", "investigated":["Read the retained correction"],
            "recommendation":"Retain work while reconciling its contract"
        })).unwrap(), "worker", "agent", &p).unwrap();
            store
            .answer_details(
                &d.id,
                d.version,
                &dm::AnswerInput {
                    text:
                        "Revise the implementation notes; preserve the correction and revalidate it"
                            .into(),
                    ..Default::default()
                },
                "Human",
                &p,
            )
            .unwrap();
            dm::pending_for_task(root.path(), "A")
                .unwrap()
                .unwrap()
                .apply(&mut task.task_runtime);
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
            acknowledgement:response.digest.clone(),interpretation:"Revised notes retain qualification obligations".into(),
            action:dm::SupervisorResponseAction::Replan, configuration:None,deferred_verifications:vec![],clarification:None,
            patch:Some(dm::Patch {plan_id:plan.id.clone(),base_graph_version:plan.graph_version,idempotency_key:response.job.id.clone(),
                reason:"Reviewed correction contract".into(),decision_refs:vec![],metadata_changes:Default::default(),
                operations:vec![dm::Operation::UpdateTask {task_id:"A".into(),changes:std::collections::BTreeMap::from([
                    ("notes".into(),json!("Use the current setup, keep supported-environment validation outstanding"))
                ])}]}),
        };
        self.store
            .complete_supervisor_response(&response.job.id, "supervisor", &proposal)
            .unwrap();
        assert_eq!(
            self.store
                .supervisor_responses()
                .unwrap()
                .into_iter()
                .find(|job| job.id == response.job.id)
                .unwrap()
                .status,
            "awaiting_approval"
        );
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

fn assert_retained_fix_resumes(mut fixture: Fixture) {
    fixture.approve();
    assert_applied_retained_fix_resumes(fixture);
}

fn assert_applied_retained_fix_resumes(fixture: Fixture) {
    let root = fixture.root.path();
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
    fixture.approve();
    std::fs::write(fixture.worker.join("evidence.txt"), "later operator edit").unwrap();
    let rows = fixture.rows();
    assert!(ensure_decision_context_ready(fixture.root.path(), "A").is_err());
    assert_eq!(fixture.rows(), rows);
    assert_eq!(
        std::fs::read_to_string(fixture.worker.join("evidence.txt")).unwrap(),
        "later operator edit"
    );
}
