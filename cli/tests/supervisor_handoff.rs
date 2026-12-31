//! Restart the real supervisor and coordinator with only the AI provider replaced.
#![cfg(unix)]
#[path = "support/handoff/capture_wait.rs"]
mod capture_wait;
#[path = "support/handoff/confirmations.rs"]
mod confirmations;
#[path = "support/handoff/event_export.rs"]
mod event_export;
#[path = "support/handoff/execution.rs"]
mod execution;
#[path = "support/handoff/fixture.rs"]
mod fixture;
#[path = "support/handoff/inspect_diff.rs"]
mod inspect_diff;
#[path = "support/handoff/ownership.rs"]
mod ownership;
#[path = "support/handoff/restore.rs"]
mod restore;
#[path = "../src/test_support/skills.rs"]
mod skills;
#[path = "support/handoff/startup_wait.rs"]
mod startup_wait;

use fixture::git;
use macc_core::{
    coordinator::decisions as dm,
    coordinator_storage::{CoordinatorStorage, SqliteStorage},
    session_store as ss,
};
use std::{fs, os::unix::process::ExitStatusExt, path::Path, process::Command};

const MACC: &str = env!("CARGO_BIN_EXE_macc");

fn command(root: &Path, program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(root)
        .env("HOME", root.join(".macc/home"))
        .env("TOKIO_WORKER_THREADS", "2")
        .env("MACC_PROTOCOL_CLI", MACC);
    cmd
}

// The launcher returns once the daemon is ready. Never inherit the test
// terminal or wait for a client selection before the worker can start.
fn run_headless(mut cmd: Command) -> std::process::Output {
    cmd.args(["coordinator", "run", "--no-client", "--no-supervisor"])
        .output()
        .expect("launch headless coordinator")
}

fn interrupt(root: &Path, boundary: &str) {
    let bin = root.join(".macc/bin");
    fs::create_dir_all(&bin).unwrap();
    fixture::executable(
        &bin.join("git"),
        include_str!("support/handoff/interrupt.sh"),
    );
    let path = std::env::var_os("PATH").unwrap();
    let marker = root.join(".macc/interrupted");
    let output = command(root, "bash")
        .args([
            "-c",
            r#"export SYNC_PID=$$; exec "$@" "#,
            "sync",
            MACC,
            "coordinator",
            "sync",
        ])
        .env("ROOT", root)
        .env("WORKER", root.join(".macc/worktree/worker-01"))
        .env("BOUNDARY", boundary)
        .env("ORIGINAL_PATH", &path)
        .env(
            "PATH",
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap(),
        )
        .output()
        .unwrap();
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGKILL),
        "{boundary}: {output:?}"
    );
    assert_eq!(fs::read_to_string(&marker).unwrap(), boundary);
    fs::remove_file(marker).unwrap();
}

#[test]
fn retry_retained_owner_publication() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    let worker = root.join(".macc/worktree/worker-01");
    let old = git(&worker, &["rev-parse", "HEAD"]);
    let target = git(root, &["rev-parse", "HEAD"]);
    let initial = git(&worker, &["write-tree"]);
    // No registry rewind, repair, unlock, or file restoration between processes.
    let inventory = worker.join(".macc/persistent/generated-project-files.json");
    for boundary in [
        "contract-intent",
        "contract-file",
        "contract",
        "receipt",
        "files",
        "index",
        "head",
        "checkpoint",
    ] {
        interrupt(root, boundary);
        let snap = db.load_snapshot().unwrap();
        let task = snap.registry.find_task("A").unwrap();
        assert_eq!(task.state, "blocked");
        assert_eq!(task.task_runtime.claim_id.as_deref(), Some("retained-dev"));
        assert!(!root.join(".macc/launches").exists());
        assert_eq!(
            git(&worker, &["rev-parse", "HEAD"]),
            if matches!(boundary, "head" | "checkpoint") {
                &target
            } else {
                &old
            }
            .as_str()
        );
        let record = fs::read(&inventory).unwrap();
        let ownership: serde_json::Value = serde_json::from_slice(&record).unwrap();
        if matches!(boundary, "contract-intent" | "contract-file") {
            assert_eq!(git(&worker, &["write-tree"]), initial);
            assert_eq!(ownership["scoped_write"]["task"], "A");
            assert!(ss::inspect(root)
                .unwrap()
                .checkpoints
                .iter()
                .all(|c| c.reason != "reviewed_supervisor_contract_reconciliation"));
            dm::check_applied_response_launch(root).unwrap();
            assert_eq!(
                fs::read(&inventory).unwrap(),
                record,
                "preview wrote ownership"
            );
            continue;
        }
        assert!(ownership.get("scoped_write").is_none());
        assert_eq!(
            git(&worker, &["write-tree"]) == initial,
            matches!(boundary, "contract" | "receipt" | "files")
        );
        assert_eq!(
            fs::read(worker.join("prd.json")).unwrap() == fs::read(root.join("prd.json")).unwrap(),
            !matches!(boundary, "contract" | "receipt")
        );
        let view = ss::inspect(root).unwrap();
        let contract = view
            .checkpoints
            .iter()
            .find(|c| c.reason == "reviewed_supervisor_contract_reconciliation")
            .unwrap();
        assert_eq!(
            ss::events(root, &contract.id)
                .unwrap()
                .iter()
                .any(|e| e["type"] == "checkpoint_git_handoff"),
            boundary != "contract"
        );
        assert_eq!(
            view.checkpoints
                .iter()
                .any(|c| c.reason == "verified_git_handoff"),
            boundary == "checkpoint"
        );
    }
    dm::check_applied_response_launch(root).unwrap();
    retry(root, &db);
}

// The last durable boundary is the registry commit. The incident is no
// longer blocked here, so ordinary coordinator startup must consume it.
#[test]
fn cold_start_after_registry_publication() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    interrupt(root, "registry");
    let snapshot = db.load_snapshot().unwrap();
    let task = snapshot.registry.find_task("A").unwrap();
    assert_eq!(task.state, "todo");
    assert_eq!(task.task_runtime.claim_id.as_deref(), Some("retained-dev"));
    assert_eq!(
        task.task_runtime.extra["repair_resume"]["base"],
        git(root, &["rev-parse", "HEAD"])
    );
    assert!(!root.join(".macc/launches").exists());
    for _ in 0..2 {
        dm::check_applied_response_launch(root).unwrap();
    }
    let output = run_headless(command(root, MACC));
    assert!(output.status.success(), "{output:?}");
    wait(root, "managed performer", || {
        root.join(".macc/launches").exists()
    });
    #[cfg(target_os = "linux")]
    let live = execution::observe_managed_worker(root, &db);
    fs::write(root.join(".macc/finish"), "").unwrap();
    #[cfg(target_os = "linux")]
    live();
    acknowledged(root, &db);
}

fn wait(root: &Path, why: &str, mut ready: impl FnMut() -> bool) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(90);
    while !ready() {
        if std::time::Instant::now() >= end {
            report_logs(root);
            panic!("timeout waiting for {why}");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn report_logs(root: &Path) {
    for component in ["coordinator", "supervisor"] {
        let dir = root.join(".macc/log").join(component);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) => {
                eprintln!("{}: {error}", dir.display());
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.ends_with("latest.json") || path.extension().is_some_and(|ext| ext == "md") {
                match fs::read_to_string(&path) {
                    Ok(text) => {
                        let mut tail = text.lines().rev().take(18).collect::<Vec<_>>();
                        tail.reverse();
                        eprintln!("{}\n{}", path.display(), tail.join("\n"));
                    }
                    Err(error) => eprintln!("{}: {error}", path.display()),
                }
            }
        }
    }
}

struct Supervisor(std::process::Child);
impl Drop for Supervisor {
    fn drop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            unsafe {
                libc::kill(self.0.id() as i32, libc::SIGTERM);
            }
            for _ in 0..100 {
                if self.0.try_wait().unwrap().is_some() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn retry(root: &Path, db: &SqliteStorage) {
    retry_with(root, db, command(root, MACC));
}

fn retry_with(root: &Path, db: &SqliteStorage, mut cmd: Command) {
    let supervisor = Supervisor(
        cmd.args(["supervisor", "start", "--retry"])
            .spawn()
            .unwrap(),
    );
    let file = root.join(".macc/log/supervisor/old-1-attempt-1/report.json");
    let report = || {
        fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
    };
    wait(root, "supervisor restart", || {
        report().is_some_and(|r| {
            matches!(
                r["intervention"]["status"].as_str(),
                Some("recovered" | "escalated")
            )
        })
    });
    let report = report().unwrap();
    let action = &report["intervention"];
    assert_eq!(action["status"], "recovered", "{}", action["detail"]);
    assert_eq!(action["restart_only"], true);
    assert!(action["restart_pid"].is_number());
    assert_eq!(action["repair_rounds"], 0);
    drop(supervisor);
    fs::write(root.join(".macc/finish"), "").unwrap();
    acknowledged(root, db);
}

fn acknowledged(root: &Path, db: &SqliteStorage) {
    wait(
        root,
        "new coordinator run to record the deliberate stop",
        || {
            db.get_latest_coordinator_run()
                .unwrap()
                .is_some_and(|run| run.run_id.starts_with("queue-") && run.status == "blocked")
        },
    );
    let worker = root.join(".macc/worktree/worker-01");
    let target = git(root, &["rev-parse", "HEAD"]);
    assert_eq!(
        fs::read_to_string(root.join(".macc/launches")).unwrap(),
        format!("{}\n{target}\n", worker.display())
    );
    let output = fs::read_to_string(root.join(".macc/ack")).unwrap();
    let id = output
        .lines()
        .find_map(|s| s.strip_prefix("MACC_CHECKPOINT_ACK: "))
        .unwrap()
        .strip_suffix(" task=A phase=dev")
        .unwrap();
    let checkpoint = ss::checkpoints::get(root, id).unwrap();
    assert_eq!(checkpoint.reason, "invocation_started");
    assert_eq!(checkpoint.source_revision, target);
    let contract = &checkpoint.mandatory_task;
    assert_eq!(contract["android_validation"], true);
    assert_eq!(
        contract["tasks"][0]["acceptance_criteria"][1],
        "Verify retention and sender veto"
    );
    let queue = macc_core::prd_queue::load(root).unwrap();
    assert_eq!(queue.next, 0);
    assert_eq!(queue.entries[1].path, "future.json");
    let view = ss::inspect(root).unwrap();
    let verified = view
        .checkpoints
        .iter()
        .find(|c| c.reason == "verified_git_handoff")
        .unwrap();
    assert_ne!(verified.id, id);
    let verified = ss::checkpoints::get(root, &verified.id).unwrap();
    assert_eq!(
        verified.worktree_dirty_digest,
        checkpoint.worktree_dirty_digest
    );
    assert_eq!(verified.source_hashes, checkpoint.source_hashes);
    assert!(view.sessions.iter().any(|session| {
        let events = ss::events(root, &session.id).unwrap();
        events
            .iter()
            .any(|e| e["type"] == "session_reserved" && e["payload"]["checkpoint_id"] == id)
            && events.iter().any(|e| {
                e["type"] == "checkpoint_saved"
                    && e["payload"]["acknowledged"] == true
                    && e["payload"]["outcome"] == "precondition_unmet"
            })
    }));
    let snapshot = db.load_snapshot().unwrap();
    let task = snapshot.registry.find_task("A").unwrap();
    assert_eq!(task.state, "blocked");
    assert!(task
        .task_runtime
        .unmet_preconditions
        .iter()
        .any(|reason| reason.contains("Fixture stops after acknowledgement")));
    let claim = task.task_runtime.claim_id.as_ref().unwrap();
    assert_ne!(claim, "retained-dev");
    dm::refresh_supervised_resume(root).unwrap();
    let store = dm::Store::open(root).unwrap();
    let jobs = store.supervisor_responses().unwrap();
    assert_eq!(jobs.len(), 1);
    let observation = jobs[0].resume.iter().find(|v| v.task_id == "A").unwrap();
    assert_eq!(
        observation.status, "context_acknowledged",
        "{observation:?}"
    );
    assert_eq!(observation.attempt_id.as_ref(), Some(claim));
    assert!(observation.acknowledged_at.is_some());
    assert!(output.lines().any(|s| s
        == format!(
            "MACC_DECISION_ACK: {}",
            observation.context_digest.as_ref().unwrap()
        )));
    assert_eq!(
        git(&worker, &["show", ":code.txt"]),
        "staged retained correction"
    );
    assert_eq!(
        fs::read_to_string(worker.join("code.txt")).unwrap(),
        "unfinished retained correction"
    );
    for i in 1..32 {
        assert_eq!(
            fs::read_to_string(worker.join(format!("tracked-{i}"))).unwrap(),
            "change"
        );
    }
    for i in 0..1936 {
        assert_eq!(
            fs::read_to_string(worker.join(format!("capture-{i}"))).unwrap(),
            format!("evidence {i}")
        );
    }
}

#[test]
fn interrupted_scoped_write_needs_exact_bytes_and_live_authority() {
    use ss::checkpoints::recovery::{ensure_decision_context_ready, preview_decision_context};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    let worker = root.join(".macc/worktree/worker-01");
    let file = worker.join("worktree.prd.json");
    let inventory = worker.join(".macc/persistent/generated-project-files.json");
    let before = fs::read(&inventory).unwrap();
    interrupt(root, "contract-file");
    let intent = fs::read(&inventory).unwrap();
    let exact = fs::read(&file).unwrap();
    let refused = || {
        let bytes = fs::read(&file).unwrap();
        let ownership = fs::read(&inventory).unwrap();
        assert!(preview_decision_context(root, "A").is_err());
        assert!(ensure_decision_context_ready(root, "A").is_err());
        assert_eq!(fs::read(&file).unwrap(), bytes);
        assert_eq!(fs::read(&inventory).unwrap(), ownership);
        assert!(!root.join(".macc/launches").exists());
    };
    // Same JSON, different bytes. Neither a reviewed decision nor an
    // interrupted write can authorize a third local version.
    fs::write(&file, [exact.as_slice(), b"\n"].concat()).unwrap();
    refused();
    fs::write(&file, &exact).unwrap();
    // Exact approved bytes without a durable intent must not be adopted.
    fs::write(&inventory, &before).unwrap();
    refused();
    fs::write(&inventory, &intent).unwrap();
    let original = db.load_snapshot().unwrap();
    let mut other = db.load_snapshot().unwrap();
    other
        .registry
        .find_task_mut("A")
        .unwrap()
        .task_runtime
        .claim_id = Some("different".into());
    db.save_snapshot(&other).unwrap();
    refused();
    db.save_snapshot(&original).unwrap();
    preview_decision_context(root, "A").unwrap();
    let mut store = dm::Store::open(root).unwrap();
    let job = store
        .supervisor_responses()
        .unwrap()
        .into_iter()
        .find(|j| j.proposal_decision_id.is_some())
        .unwrap();
    let owner = store.decision(&job.decision_id).unwrap();
    store
        .revoke(
            &owner.id,
            owner.version,
            "Human",
            "Withdraw publication approval",
        )
        .unwrap();
    refused();
}
