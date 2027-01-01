//! Exercise the real launcher, its daemon and a retained Git checkout.
use super::*;
use macc_core::supervisor::instance::{self, Instance};
use std::os::unix::fs::PermissionsExt;

const INTENT: &str = ".macc/state/supervisor-worktree-creation.json";

struct Daemon<'a>(&'a Path, uuid::Uuid);
impl Drop for Daemon<'_> {
    fn drop(&mut self) {
        let _ = instance::stop(self.0, Some(self.1));
    }
}

fn start_checkout(root: &Path, block: bool) -> Daemon<'_> {
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut run = db.get_latest_coordinator_run().unwrap().unwrap();
    run.status = "success".into();
    db.upsert_coordinator_run(&run).unwrap();
    let base = macc_core::git::resolve_ref(root, "HEAD").unwrap();
    let branch = "macc/supervisor/startup";
    git(root, &["branch", branch, &base]);
    std::fs::create_dir_all(root.join(".macc/worktree")).unwrap();
    std::fs::write(root.join(INTENT), json!({
        "project":root.canonicalize().unwrap(), "slot":1,
        "owner":{"incident_id":"prior-run", "base":base, "branch":"master", "repair_branch":branch}
    }).to_string()).unwrap();
    let bin = root.join(".macc/test-bin");
    std::fs::create_dir(&bin).unwrap();
    let shim = bin.join("git");
    std::fs::write(
        &shim,
        r#"#!/bin/sh
set -eu
PATH="$ORIGINAL_PATH"
export PATH
if [ "$1" = worktree ] && [ "${2-}" = add ]; then
  echo $$ > .macc/git-child
  if [ "$BLOCK" = yes ]; then
    trap 'wait; exit 143' TERM
    sleep 60 &
    echo $! > .macc/git-descendant
    wait
    exit 1
  fi
  sleep 12
fi
exec git "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let old = std::env::var_os("PATH").unwrap();
    let path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&old))).unwrap();
    std::fs::write(
        root.join(".macc/state/supervisor-ready"),
        uuid::Uuid::new_v4().to_string(),
    )
    .unwrap();
    std::fs::write(
        root.join(".macc/state/supervisor-health.json"),
        r#"{"health":{"status":"healthy"}}"#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_macc"))
        .current_dir(root)
        .env("PATH", path)
        .env("ORIGINAL_PATH", old)
        .env("BLOCK", if block { "yes" } else { "no" })
        .env("TOKIO_WORKER_THREADS", "1")
        .env("RUST_LOG", "info")
        .args(["supervisor", "start", "--daemon", "--retry"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let current = Instance::running(root).unwrap().unwrap();
    let daemon = Daemon(root, current.generation);
    assert!(current.ready().unwrap());
    wait_for(|| {
        root.join(".macc/git-child").exists() && health(root)["startup_stage"] == "checkout"
    });
    daemon
}

fn health(root: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(root.join(".macc/state/supervisor-health.json")).unwrap())
        .unwrap()
}

#[test]
fn daemon_monitors_while_retained_checkout_exceeds_ten_seconds() {
    let temp = fixture(false);
    let root = temp.path();
    let daemon = start_checkout(root, false);
    let first = health(root);
    assert_eq!(first["health"]["status"], "starting");
    assert!(first["detail"].as_str().unwrap().contains("supervisor-01"));
    wait_for(|| health(root)["checked_at"] != first["checked_at"]);
    assert_eq!(health(root)["startup_stage"], "checkout");
    wait_for(|| !root.join(INTENT).exists() && health(root)["health"]["status"] == "completed");
    assert!(root
        .join(".macc/worktree/supervisor-01/.macc/supervisor-owner.json")
        .is_file());
    assert_eq!(
        Instance::running(root).unwrap().unwrap().generation,
        daemon.1
    );
    let log = std::fs::read_to_string(root.join(".macc/log/supervisor/daemon.log")).unwrap();
    assert!(
        log.contains("checkout") && log.contains("verification"),
        "{log}"
    );
}

#[test]
fn daemon_stop_during_checkout_reaps_git_and_preserves_intent() {
    let temp = fixture(false);
    let root = temp.path();
    let daemon = start_checkout(root, true);
    let pid = std::fs::read_to_string(root.join(".macc/git-child"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let child = root.join(".macc/git-descendant");
    wait_for(|| child.metadata().is_ok_and(|m| m.len() > 0));
    let descendant = std::fs::read_to_string(child)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    drop(daemon);
    assert!(!macc_core::coordinator::helpers::is_pid_running(descendant));
    assert!(!macc_core::coordinator::helpers::is_pid_running(pid));
    assert!(root.join(INTENT).is_file());
    assert!(!root.join(".macc/state/supervisor-ready").exists());
    assert!(Instance::running(root).unwrap().is_none());
}

#[test]
fn stopped_worker_reconciliation_is_scoped_and_repeatable() {
    use macc_core::coordinator::state_runtime::reconcile_stopped_workers;
    let temp = fixture(false);
    let paths = ProjectPaths::from_root(temp.path());
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = db.load_snapshot().unwrap();
    let mut run = db.get_latest_coordinator_run().unwrap().unwrap();
    for (id, epoch, pid) in [
        ("GHOST", 1, 99999999),
        ("LIVE", 1, std::process::id() as i64),
        ("OLDER", 0, 99999999),
        ("RETAIN", 1, 99999999),
        ("RECENT", 1, 99999999),
    ] {
        let mut task = Task {
            id: id.into(),
            state: "claimed".into(),
            ..Default::default()
        };
        let rt = &mut task.task_runtime;
        rt.pid = Some(pid);
        rt.claim_id = Some(format!("claim-{id}"));
        rt.run_id = Some(run.run_id.clone());
        rt.coordinator_epoch = Some(epoch);
        rt.current_phase = Some("dev".into());
        rt.status = Some("running".into());
        if id == "RECENT" {
            rt.last_heartbeat = Some(chrono::Utc::now().to_rfc3339());
        }
        if id == "RETAIN" {
            let path = paths.root.join(".macc/worktree/worker-01");
            git(
                &paths.root,
                &["worktree", "add", "-b", "retained", path.to_str().unwrap()],
            );
            std::fs::write(path.join("new.txt"), "evidence").unwrap();
            task.worktree = Some(
                serde_json::from_value(json!({"branch":"retained","worktree_path":path})).unwrap(),
            );
        }
        snapshot.registry.tasks.push(task);
    }
    db.save_snapshot(&snapshot).unwrap();
    run.pid = std::process::id() as i64;
    db.upsert_coordinator_run(&run).unwrap();
    assert_eq!(reconcile_stopped_workers(&paths, 90).unwrap(), 0);
    run.pid = 99999999;
    db.upsert_coordinator_run(&run).unwrap();
    assert_eq!(reconcile_stopped_workers(&paths, 90).unwrap(), 2);
    assert_eq!(reconcile_stopped_workers(&paths, 90).unwrap(), 0);
    let current = db.load_registry().unwrap();
    assert_eq!(current.find_task("GHOST").unwrap().state, "todo");
    assert_eq!(current.find_task("RETAIN").unwrap().state, "blocked");
    assert!(current.find_task("RETAIN").unwrap().worktree.is_some());
    for id in ["LIVE", "OLDER", "RECENT"] {
        assert_eq!(current.find_task(id).unwrap().state, "claimed");
    }
}
