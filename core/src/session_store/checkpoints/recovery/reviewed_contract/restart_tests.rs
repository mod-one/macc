use super::*;
use crate::coordinator::control_plane::sync_registry_from_prd_native;

#[path = "capture_wait_tests.rs"]
mod capture_wait_tests;
#[path = "checkout_tests.rs"]
mod checkout_tests;
#[path = "preview_tests.rs"]
mod preview_tests;

fn restart_process() -> std::process::Command {
    // Cargo may relink the test executable during another test run.
    #[cfg(target_os = "linux")]
    let mut cmd = std::process::Command::new("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", std::thread::current().name().unwrap()]);
    cmd
}

fn approved() -> Fixture {
    let mut f = Fixture::with_source(
        false,
        false,
        dm::InstructionScope::Task,
        false,
        Some(&keep_question()),
    );
    f.propose_replan();
    f.approve();
    f
}

fn git(path: &Path, args: &[&str]) -> String {
    git_state::text(path, args).unwrap()
}

#[test]
fn changed_admin_config_and_approved_prd_survive_restart_before_worker_ack() {
    const ROOT: &str = "MACC_TEST_RESTART_CHECKPOINT_ROOT";
    if let Some(path) = std::env::var_os(ROOT) {
        let path = Path::new(&path);
        dm::check_applied_response_launch(path).unwrap();
        use crate::coordinator::tick_progress::{self, recovery};
        tick_progress::enter(path, "restart", 2, recovery::STARTUP, None).unwrap();
        recovery::scoped(path, "restart", 2, || {
            sync_registry_from_prd_native(path, &path.join("prd.json"), None).unwrap();
        });
        let progress = tick_progress::read(path).unwrap().unwrap();
        assert_eq!(
            progress.recovery["A"].step,
            recovery::Step::RegistryPublished
        );
        return;
    }
    let mut f = Fixture::with_candidate(
        false,
        false,
        dm::InstructionScope::Task,
        false,
        Some(&keep_question()),
        |_| {},
        |root, worker| {
            let paths = crate::ProjectPaths::from_root(root);
            let mut config = crate::load_canonical_config(&paths.config_path).unwrap();
            config
                .automation
                .supervisor
                .get_or_insert_with(Default::default)
                .max_repair_rounds = 3;
            crate::save_canonical_config(&paths, &config).unwrap();
            for n in 1..32 {
                std::fs::write(root.join(format!("tracked-{n}")), "base").unwrap();
            }
            git(root, &["add", "-f", ".macc/macc.yaml", "tracked-*"]);
            git(
                root,
                &["commit", "-qm", "Tracked settings and worker baseline"],
            );
            git(worker, &["merge", "--ff-only", "main"]);
            for n in 1..32 {
                std::fs::write(worker.join(format!("tracked-{n}")), "retained").unwrap();
            }
            for n in 1..1936 {
                std::fs::write(worker.join(format!("capture-{n}")), n.to_string()).unwrap();
            }
        },
    );
    f.propose_replan();
    f.approve();
    let root = f.root.path();
    let paths = crate::ProjectPaths::from_root(root);
    let mut config = crate::load_canonical_config(&paths.config_path).unwrap();
    config
        .automation
        .supervisor
        .get_or_insert_with(Default::default)
        .max_repair_rounds = 10;
    crate::save_canonical_config(&paths, &config).unwrap();
    git(root, &["add", "-f", ".macc/macc.yaml", "prd.json"]);
    git(
        root,
        &[
            "commit",
            "-qm",
            "Administrative change alongside publication",
        ],
    );
    let target = git(root, &["rev-parse", "HEAD"]);
    let old = git(&f.worker, &["rev-parse", "HEAD"]);
    assert_eq!(
        git(root, &["diff", "--name-only", &old, &target]),
        ".macc/macc.yaml\nprd.json"
    );
    let retained_tree = crate::git::worktree_content_tree(&f.worker).unwrap();
    // The operator's contract was already applied when the first sync died.
    ensure_decision_context_ready(root, "A").unwrap();
    let initial = f.storage().load_snapshot().unwrap();
    let lock = f.worker.join(".macc/repair-checkout-index.lock");
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::write(&lock, "foreign lock").unwrap();
    // Exit the synchronizing process before the performer has a chance to start.
    let status = restart_process().env(ROOT, root).status().unwrap();
    assert!(status.success());
    let mut snapshot = f.storage().load_snapshot().unwrap();
    let t = snapshot.registry.find_task("A").unwrap();
    assert_eq!(t.state, "todo", "{:?}", t.task_runtime);
    assert_eq!(t.current_phase(), "dev");
    assert_eq!(git(&f.worker, &["rev-parse", "HEAD"]), target);
    assert_eq!(
        git(&f.worker, &["show", ":code.txt"]),
        "staged retained correction"
    );
    assert_eq!(
        std::fs::read_to_string(f.worker.join("code.txt")).unwrap(),
        "unfinished retained correction"
    );
    assert_eq!(
        std::fs::read_to_string(f.worker.join("evidence.txt")).unwrap(),
        "retained untracked evidence"
    );
    assert_eq!(std::fs::read_to_string(lock).unwrap(), "foreign lock");
    let (db, a) = db::active(root).unwrap();
    let checkpoint = latest(&db, &a.project_id, "A", "performer")
        .unwrap()
        .unwrap();
    assert_eq!(checkpoint.source_revision, target);
    assert_eq!(
        checkpoint.worktree_dirty_digest,
        git_state::snapshot(&f.worker).unwrap().digest
    );
    assert_eq!(checkpoint.reason, "verified_git_handoff");
    let raw: String=db.query_row("SELECT payload_json FROM session_events WHERE event_type='checkpoint_git_handoff' ORDER BY rowid DESC LIMIT 1",[],|row| row.get(0)).unwrap();
    let receipt: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(receipt["from"], old);
    assert_eq!(receipt["to"], target);
    assert_eq!(receipt["claim"], "retained-dev");
    assert_eq!(receipt["original_tree"], retained_tree);
    assert_eq!(
        receipt["tree"],
        crate::git::worktree_content_tree(&f.worker).unwrap()
    );
    assert_eq!(receipt["index"], git(&f.worker, &["write-tree"]));
    assert!(receipt["binding"]["contract_receipt_sha256"].is_string());
    let event:String=db.query_row("SELECT payload_json FROM session_events WHERE event_type='checkpoint_reconciled' ORDER BY rowid DESC LIMIT 1",[],|row| row.get(0)).unwrap();
    let published: Value = serde_json::from_str(&event).unwrap();
    assert_eq!(published["git_handoff_sha256"], digest(raw.as_bytes()));
    assert_eq!(published["replacement_checkpoint"], checkpoint.id);
    assert_eq!(
        git(&f.worker, &["diff", "--name-only", "HEAD"])
            .lines()
            .count(),
        32
    );
    assert_eq!(
        git(&f.worker, &["ls-files", "--others", "--exclude-standard"])
            .lines()
            .count(),
        1936
    );
    drop(db);
    let rows = f.rows();
    // Replacement committed, coordinator registry publication interrupted.
    f.storage().save_snapshot(&initial).unwrap();
    dm::check_applied_response_launch(root).unwrap();
    sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
    snapshot = f.storage().load_snapshot().unwrap();
    assert_eq!(snapshot.registry.find_task("A").unwrap().state, "todo");
    assert_eq!(rows, f.rows());
    dm::check_applied_response_launch(root).unwrap();
    sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
    dm::check_applied_response_launch(root).unwrap();
    assert_eq!(rows, f.rows());
    super::super::super::super::verify_launch(root, "A", "dev", &f.worker).unwrap();
    let request = super::super::super::tests::request_for(root, &f.worker);
    let prepared = prepare(root, &request).unwrap();
    let new_id = prepared.checkpoint_id.as_deref().unwrap();
    assert_ne!(new_id, checkpoint.id);
    assert_eq!(
        prepared.acknowledgement.unwrap(),
        format!("MACC_CHECKPOINT_ACK: {new_id} task=A phase=dev")
    );
    let (db, a) = db::active(root).unwrap();
    let launched = latest(&db, &a.project_id, "A", "performer")
        .unwrap()
        .unwrap();
    assert_eq!(launched.source_revision, target);
    assert_eq!(
        launched.worktree_dirty_digest,
        checkpoint.worktree_dirty_digest
    );
    drop(db);
    let policy = dm::policy(root).unwrap();
    let plan = f.store.plan(&f.plan.id).unwrap();
    let (ctx, _) = f
        .store
        .issue(&plan, "A", "new-dev", "dev", &f.worker, &policy)
        .unwrap();
    f.store
        .issued(&plan.id, "new-dev", "dev", &ctx.render(), &policy)
        .unwrap();
    let rt = &mut snapshot.registry.find_task_mut("A").unwrap().task_runtime;
    rt.claim_id = Some("new-dev".into());
    rt.pid = Some(std::process::id().into());
    rt.started_at = Some(chrono::Utc::now().to_rfc3339());
    f.storage().save_snapshot(&snapshot).unwrap();
    f.store
        .complete(
            &plan.id,
            "new-dev",
            "dev",
            &format!("MACC_DECISION_ACK: {}", ctx.context_digest),
            &policy,
        )
        .unwrap();
    dm::refresh_supervised_resume(root).unwrap();
    assert!(f.store.supervisor_responses().unwrap().iter().any(|j| j
        .resume
        .iter()
        .any(|r| r.task_id == "A" && r.status == "context_acknowledged")));
}

fn publish_notes(f: &mut Fixture, id: &str, key: &str) {
    let root = f.root.path();
    let registry = f.storage().load_snapshot().unwrap().registry;
    let plan = f.store.plan(&f.plan.id).unwrap();
    f.store
        .apply_patch(
            &plan.id,
            &dm::Patch {
                plan_id: plan.id.clone(),
                base_graph_version: plan.graph_version,
                idempotency_key: key.into(),
                reason: "Record independent work".into(),
                decision_refs: vec![],
                metadata_changes: Default::default(),
                operations: vec![dm::Operation::UpdateTask {
                    task_id: id.into(),
                    changes: std::collections::BTreeMap::from([("notes".into(), json!(key))]),
                }],
            },
            &registry,
            "Human",
        )
        .unwrap();
    f.store.project(root).unwrap();
}

fn assert_owner_withheld(f: &Fixture) {
    let plan = f.store.plan(&f.plan.id).unwrap();
    let registry = f.storage().load_snapshot().unwrap().registry;
    assert!(f
        .store
        .applicable_owner_answers(&plan, "A")
        .unwrap()
        .is_empty());
    assert!(f
        .store
        .retained_owner_answer(&plan, &registry.tasks[0])
        .unwrap()
        .is_none());
    dm::refresh_supervised_resume(f.root.path()).unwrap();
    assert!(f.store.supervisor_responses().unwrap().iter().any(|job| job
        .resume
        .iter()
        .any(|r| r.task_id == "A" && r.status == "superseded")));
    assert!(ensure_decision_context_ready(f.root.path(), "A").is_err());
}

#[test]
fn changed_transitive_dependency_invalidates_owner_answer() {
    let mut f = Fixture::with_candidate(
        false,
        false,
        dm::InstructionScope::Task,
        false,
        Some(&keep_question()),
        |graph| {
            graph["tasks"][0]["dependencies"] = json!(["MID"]);
            graph["tasks"].as_array_mut().unwrap().extend([
                json!({"id":"MID","dependencies":["DEP"]}),
                json!({"id":"DEP","notes":"original"}),
            ]);
        },
        |_, _| {},
    );
    f.propose_replan();
    f.approve();
    publish_notes(&mut f, "DEP", "changed-dependency");
    assert_owner_withheld(&f);
    // Endpoint equality must not hide a change followed by a revert.
    publish_notes(&mut f, "DEP", "original");
    assert_owner_withheld(&f);
}

#[test]
fn revoked_owner_answer_cannot_authorize_the_old_publication() {
    let mut f = approved();
    publish_notes(&mut f, "B", "unrelated");
    let d = f.store.decision(&f.response.job.decision_id).unwrap();
    f.store
        .revoke(&d.id, d.version, "Human", "Withdraw the exception")
        .unwrap();
    assert_owner_withheld(&f);
}

#[test]
fn revoking_an_intervening_publication_invalidates_the_chain() {
    let mut f = approved();
    let root = f.root.path();
    let plan = f.store.plan(&f.plan.id).unwrap();
    let policy = dm::policy(root).unwrap();
    let request = serde_json::from_value(json!({
        "idempotency_key":"independent","kind":"decision","task_id":"B","risk":"critical",
        "question":"Which B notes?", "investigated":["Read acceptance criteria"],
        "recommendation":"Keep verification open",
        "proposed_patch":{"plan_id":plan.id,"base_graph_version":plan.graph_version,
            "idempotency_key":"notes-b","reason":"Clarify independent work",
            "operations":[{"op":"update_task","task_id":"B","changes":{"notes":"Independent notes"}}]}
    })).unwrap();
    let d = f
        .store
        .submit(&plan, request, "agent:B:dev", "agent", &policy)
        .unwrap();
    let answer = f
        .store
        .answer_details(
            &d.id,
            d.version,
            &dm::AnswerInput {
                response_mode: Some(dm::AnswerMode::Structured),
                text: "Publish notes".into(),
                apply_patch: true,
                ..Default::default()
            },
            "Human",
            &policy,
        )
        .unwrap();
    f.store.project(root).unwrap();
    let current = f.store.plan(&plan.id).unwrap();
    assert_eq!(current.graph_version, plan.graph_version + 1);
    assert_eq!(
        f.store
            .applicable_owner_answers(&current, "A")
            .unwrap()
            .len(),
        1
    );
    f.store
        .revoke(
            &answer.id,
            answer.version,
            "Human",
            "Withdraw B authorization",
        )
        .unwrap();
    assert_owner_withheld(&f);
}

#[test]
fn unrelated_publication_still_requires_exact_operation() {
    let mut f = approved();
    publish_notes(&mut f, "B", "unrelated");
    rusqlite::Connection::open(dm::Store::location(f.root.path()).unwrap())
        .unwrap()
        .execute("DELETE FROM operations WHERE key='unrelated'", [])
        .unwrap();
    assert_owner_withheld(&f);
}

#[test]
fn unrelated_publication_does_not_repeat_the_owner_question() {
    let mut f = approved();
    let registry = f.storage().load_snapshot().unwrap().registry;
    let plan = f.store.plan(&f.plan.id).unwrap();
    let answer = f
        .store
        .retained_owner_answer(&plan, &registry.tasks[0])
        .unwrap()
        .unwrap();
    publish_notes(&mut f, "B", "unrelated");
    let root = f.root.path();
    let plan = f.store.plan(&plan.id).unwrap();
    assert_eq!(
        f.store
            .retained_owner_answer(&plan, &registry.tasks[0])
            .unwrap()
            .unwrap()
            .id,
        answer.id
    );
    assert!(keep_question().matches_answer(&answer));
    let mut another = keep_question();
    another.topic = "different-topic".into();
    assert!(!another.matches_answer(&answer));
    let current = dm::digest(&dm::task_contract(&plan.graph["tasks"][0]));
    assert_eq!(
        keep_question().submit(root, &current).unwrap().id,
        answer.id
    );
    dm::refresh_supervised_resume(root).unwrap();
    assert!(f.store.supervisor_responses().unwrap().iter().any(|j| j
        .resume
        .iter()
        .any(|r| r.task_id == "A" && r.status != "superseded")));
    sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
    assert_eq!(
        f.storage().load_snapshot().unwrap().registry.tasks[0].state,
        "todo"
    );
    dm::check_applied_response_launch(root).unwrap();
    dm::check_applied_response_launch(root).unwrap();
}

#[test]
fn interrupted_handoff_requires_the_exact_recorded_content() {
    let f = approved();
    let root = f.root.path();
    ensure_decision_context_ready(root, "A").unwrap();
    let mut task = f.storage().load_snapshot().unwrap().registry.tasks[0].clone();
    task.task_runtime
        .extra
        .insert("decision_wait".into(), json!("resolved"));
    let old = git(&f.worker, &["rev-parse", "HEAD"]);
    std::fs::write(root.join("new.txt"), "published").unwrap();
    git(root, &["add", "new.txt", "prd.json"]);
    git(root, &["commit", "-qm", "Publication"]);
    let target = crate::coordinator::repair_handoff::reconcile(root, &task, "main").unwrap();
    assert_ne!(old, target);
    // Simulate process loss after updating the index, before updating the branch.
    git(&f.worker, &["update-ref", "HEAD", &old, &target]);
    std::fs::write(f.worker.join("new.txt"), "different").unwrap();
    assert!(ensure_decision_context_ready(root, "A").is_err());
    std::fs::write(f.worker.join("new.txt"), "published").unwrap();
    preview_decision_context(root, "A").unwrap();
    assert_eq!(git(&f.worker, &["rev-parse", "HEAD"]), old);
    ensure_decision_context_ready(root, "A").unwrap();
    assert_eq!(git(&f.worker, &["rev-parse", "HEAD"]), target);
    dm::check_applied_response_launch(root).unwrap();
}

#[test]
fn changed_covered_acceptance_invalidates_the_owner_receipt() {
    let mut f = approved();
    let root = f.root.path();
    let registry = f.storage().load_snapshot().unwrap().registry;
    let plan = f.store.plan(&f.plan.id).unwrap();
    f.store
        .apply_patch(
            &plan.id,
            &dm::Patch {
                plan_id: plan.id.clone(),
                base_graph_version: plan.graph_version,
                idempotency_key: "covered".into(),
                reason: "Change validation for a covered task".into(),
                decision_refs: vec![],
                metadata_changes: Default::default(),
                operations: vec![dm::Operation::UpdateTask {
                    task_id: "B".into(),
                    changes: std::collections::BTreeMap::from([(
                        "acceptance_criteria".into(),
                        json!(["A different required outcome"]),
                    )]),
                }],
            },
            &registry,
            "Human",
        )
        .unwrap();
    f.store.project(root).unwrap();
    let plan = f.store.plan(&plan.id).unwrap();
    assert!(f
        .store
        .retained_owner_answer(&plan, &registry.tasks[0])
        .unwrap()
        .is_none());
    assert!(ensure_decision_context_ready(root, "A").is_err());
}

#[test]
fn checkpoint_failures_are_bounded_and_new_evidence_allows_recovery() {
    let f = approved();
    let root = f.root.path();
    let changed = f.worker.join("evidence.txt");
    let original = std::fs::read(&changed).unwrap();
    std::fs::write(&changed, "late unreviewed change").unwrap();
    for attempt in [1, 2, 3, 3] {
        sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
        let snapshot = f.storage().load_snapshot().unwrap();
        let task = snapshot.registry.find_task("A").unwrap();
        assert_eq!(task.state, "blocked");
        assert_eq!(
            task.task_runtime.extra.get("context_refresh_attempts"),
            Some(&json!(attempt))
        );
    }
    std::fs::write(&changed, "different unreviewed content").unwrap();
    sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
    let snapshot = f.storage().load_snapshot().unwrap();
    let task = snapshot.registry.find_task("A").unwrap();
    assert_eq!(task.state, "blocked");
    assert_eq!(task.task_runtime.extra["context_refresh_attempts"], 1);

    std::fs::write(changed, original).unwrap();
    sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
    let snapshot = f.storage().load_snapshot().unwrap();
    let task = snapshot.registry.find_task("A").unwrap();
    assert_eq!(task.state, "todo", "{:?}", task.task_runtime);
    assert!(!task
        .task_runtime
        .extra
        .contains_key("context_refresh_attempts"));
}

#[test]
fn mixed_roots_restart_dispatches_only_the_independent_task() {
    use crate::coordinator::task_selector::{select_next_ready_task_typed, TaskSelectorConfig};
    let mut f = Fixture::with_candidate(
        false,
        false,
        dm::InstructionScope::Task,
        false,
        Some(&keep_question()),
        |graph| {
            let tasks = graph["tasks"].as_array_mut().unwrap();
            tasks.push(json!({"id":"C","dependencies":["A"],"acceptance_criteria":["After A"]}));
            tasks.push(json!({"id":"D","dependencies":["C"],"acceptance_criteria":["After C"]}));
        },
        |_, _| {},
    );
    f.propose_replan();
    f.approve();
    let root = f.root.path();
    let prd = root.join("prd.json");
    let sync = || {
        sync_registry_from_prd_native(root, &prd, None).unwrap();
        f.storage().load_snapshot().unwrap().registry
    };
    let initial = sync();
    assert_eq!(initial.find_task("A").unwrap().state, "todo");
    let evidence = f.worker.join("evidence.txt");
    std::fs::write(&evidence, "unreviewed edit").unwrap();
    let rows = f.rows();
    for expected in [1, 2, 3, 3] {
        dm::check_supervised_resume(root, &f.plan.id).unwrap();
        dm::check_applied_response_launch(root).unwrap();
        let registry = sync();
        assert_eq!(
            registry.find_task("A").unwrap().task_runtime.extra["context_refresh_attempts"],
            expected
        );
        for (id, code) in [("A", "E903"), ("C", "E905"), ("D", "E905")] {
            let t = registry.find_task(id).unwrap();
            assert_eq!(t.state, "blocked", "{id}: {:?}", t.task_runtime);
            assert_eq!(t.task_runtime.last_error_code.as_deref(), Some(code));
        }
        let config = TaskSelectorConfig {
            enabled_tools: vec!["codex".into()],
            default_tool: "codex".into(),
            ..Default::default()
        };
        assert_eq!(
            select_next_ready_task_typed(&registry, &config).unwrap().id,
            "B"
        );
        assert_eq!(
            std::fs::read_to_string(&evidence).unwrap(),
            "unreviewed edit"
        );
        assert_eq!(f.rows(), rows);
    }
    std::fs::write(&evidence, "retained untracked evidence").unwrap();
    dm::check_applied_response_launch(root).unwrap();
    let registry = sync();
    for id in ["A", "C", "D"] {
        assert_eq!(registry.find_task(id).unwrap().state, "todo", "{id}");
    }
    assert_eq!(registry.find_task("A").unwrap().current_phase(), "dev");
    // A changed project projection is a plan failure even with B available.
    std::fs::write(prd, r#"{"tasks":[]}"#).unwrap();
    assert!(dm::check_applied_response_launch(root).is_err());
}

#[test]
fn slow_worker_prepare_allows_another_owner_lookup_and_applied_response_launch() {
    use std::{sync::mpsc, time::Duration};
    let f = approved();
    let root = f.root.path();
    sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
    let request = super::super::super::tests::request_for(root, &f.worker);
    let other = crate::session_store::checkpoints::tests::context(root, "B", "performer", "fake-b");
    prepare(root, &other).unwrap();
    dm::check_applied_response_launch(root).unwrap();
    let (started, ready) = mpsc::channel();
    let (release, stalled) = mpsc::channel();
    std::thread::scope(|scope| {
        let req = &request;
        let worker = scope.spawn(move || {
            git_state::ON_SCAN.set(Some(Box::new(move || {
                started.send(()).unwrap();
                stalled.recv_timeout(Duration::from_secs(30)).unwrap();
            })));
            prepare(root, req)
        });
        ready.recv_timeout(Duration::from_secs(15)).unwrap();
        assert!(has_task_checkpoint(root, "B").unwrap());
        // Require an actual retained preview in the launch gate.
        git_state::ON_SCAN.set(Some(Box::new(|| {})));
        dm::check_applied_response_launch(root).unwrap();
        assert!(git_state::ON_SCAN.take().is_none());
        assert!(prepare(root, &request)
            .unwrap_err()
            .to_string()
            .contains(crate::prd_queue::reporting::RESOURCE_WAIT));
        prepare(root, &other).unwrap();
        release.send(()).unwrap();
        assert!(worker.join().unwrap().unwrap().checkpoint_id.is_some());
    });
}
