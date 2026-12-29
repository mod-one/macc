use super::*;
use macc_core::fs_lock::AdvisoryLock;

fn sync(root: &Path) {
    let output = command(root, MACC)
        .args(["coordinator", "sync"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn reserve_task(root: &Path) -> AdvisoryLock {
    // Only A has been prepared. Hold the actual marker created by prepare.
    let markers: Vec<_> = fs::read_dir(root.join(".macc/state"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("checkpoint-task-")
        })
        .collect();
    assert_eq!(markers.len(), 1);
    AdvisoryLock::try_acquire(&markers[0], "fixture capture")
        .unwrap()
        .unwrap()
}

#[test]
fn capture_contention_never_exhausts_the_retained_answer() {
    for attempts in [2, 3] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let db = fixture::setup(root);
        let worker = root.join(".macc/worktree/worker-01");
        let before = git(&worker, &["rev-parse", "HEAD"]);
        dm::check_applied_response_launch(root).unwrap();
        let capture = reserve_task(root);
        for _ in 0..attempts {
            sync(root);
            let reg = db.load_snapshot().unwrap().registry;
            let a = reg.find_task("A").unwrap();
            let rt = &a.task_runtime;
            assert_eq!(a.state, "blocked");
            assert_eq!(rt.last_error_code.as_deref(), Some("E903"));
            assert!(rt
                .last_error_message
                .as_deref()
                .unwrap()
                .contains("checkpoint_capture_busy"));
            assert_eq!(rt.extra["native_context_refresh"], true);
            assert_eq!(dm::human_wait_count(&reg), 1);
            assert!(!rt.extra.contains_key("context_refresh_attempts"));
            assert_eq!(reg.find_task("B").unwrap().state, "merged");
            assert_eq!(git(&worker, &["rev-parse", "HEAD"]), before);
        }
        drop(capture);
        for check in [false, true] {
            if check {
                dm::check_applied_response_launch(root).unwrap();
            }
            sync(root);
            let reg = db.load_snapshot().unwrap().registry;
            let a = reg.find_task("A").unwrap();
            assert_eq!(a.state, "todo", "{:?}", a.task_runtime);
            assert_eq!(a.task_runtime.claim_id.as_deref(), Some("retained-dev"));
            assert_eq!(dm::human_wait_count(&reg), 0);
            for key in [
                "context_refresh_attempts",
                "checkpoint_capture_wait_since",
                "decision_wait",
            ] {
                assert!(!a.task_runtime.extra.contains_key(key));
            }
        }
        assert_eq!(
            git(&worker, &["rev-parse", "HEAD"]),
            git(root, &["rev-parse", "HEAD"])
        );
        assert_eq!(
            fs::read_to_string(worker.join("code.txt")).unwrap(),
            "unfinished retained correction"
        );
        assert!(!root.join(".macc/launches").exists());
    }
}

#[test]
fn idle_coordinator_retries_capture_without_an_operator_signal() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    dm::check_applied_response_launch(root).unwrap();
    let capture = reserve_task(root);
    fs::write(root.join(".macc/finish"), "").unwrap();
    let output = command(root, MACC)
        .args(["coordinator", "run", "--no-supervisor"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    wait(
        root,
        "checkpoint capture wait in the running coordinator",
        || {
            let snapshot = db.load_snapshot().unwrap();
            snapshot.registry.find_task("A").is_some_and(|task| {
                task.state == "blocked"
                    && task
                        .task_runtime
                        .extra
                        .contains_key("checkpoint_capture_wait_since")
            })
        },
    );
    assert!(!root.join(".macc/launches").exists());
    drop(capture);
    acknowledged(root, &db);
}
