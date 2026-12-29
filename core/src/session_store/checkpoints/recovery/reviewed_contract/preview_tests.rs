use super::*;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(60);

fn ready() -> Fixture {
    let f = approved();
    let root = f.root.path();
    std::fs::write(root.join("new.txt"), "published").unwrap();
    git(root, &["add", "new.txt", "prd.json"]);
    git(root, &["commit", "-qm", "Published source and contract"]);
    sync_registry_from_prd_native(root, &root.join("prd.json"), None).unwrap();
    let mut snapshot = f.storage().load_snapshot().unwrap();
    snapshot.registry.find_task_mut("B").unwrap().state = "merged".into();
    f.storage().save_snapshot(&snapshot).unwrap();
    dm::check_applied_response_launch(root).unwrap();
    assert_eq!(observation(&f).status, "ready");
    f
}

fn observation(f: &Fixture) -> dm::ResponseResume {
    f.store
        .supervisor_responses()
        .unwrap()
        .into_iter()
        .find(|job| job.id == f.response.job.id)
        .unwrap()
        .resume
        .into_iter()
        .find(|item| item.task_id == "A")
        .unwrap()
}

fn index(f: &Fixture) -> PathBuf {
    git(
        &f.worker,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )
    .into()
}

#[test]
fn concurrent_launch_previews_do_not_refresh_a_cold_index() {
    let f = ready();
    let root = f.root.path();
    let index = index(&f);
    let before = std::fs::read(&index).unwrap();
    // Invalidate a clean tracked file's stat entry without changing its bytes.
    std::fs::File::options()
        .write(true)
        .open(f.worker.join("new.txt"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000))
        .unwrap();
    std::thread::scope(|scope| {
        let (started, ready) = mpsc::channel();
        let mut checks = Vec::new();
        for _ in 0..2 {
            let started = started.clone();
            let (release, stalled) = mpsc::channel();
            let thread = scope.spawn(move || {
                git_state::ON_SCAN.set(Some(Box::new(move || {
                    started.send(()).unwrap();
                    stalled.recv_timeout(TIMEOUT).unwrap();
                })));
                dm::check_applied_response_launch(root)
            });
            checks.push((release, thread));
        }
        drop(started);
        for _ in 0..2 {
            ready.recv_timeout(TIMEOUT).unwrap();
        }
        for (release, _) in &checks {
            release.send(()).unwrap();
        }
        for (_, thread) in checks {
            thread.join().unwrap().unwrap();
        }
    });
    assert_eq!(std::fs::read(&index).unwrap(), before);
    assert!(!index.with_extension("lock").exists());
    assert_eq!(observation(&f).status, "ready");
}

#[test]
fn concurrent_writer_refusal_is_rechecked_before_launch() {
    use std::process::{Command, Stdio};
    let f = ready();
    let root = f.root.path();
    let lock = index(&f).with_extension("lock");
    let (started, ready) = mpsc::channel();
    let (release, stalled) = mpsc::channel();
    std::thread::scope(|scope| {
        let first = scope.spawn(move || {
            git_state::ON_SCAN.set(Some(Box::new(move || {
                started.send(()).unwrap();
                stalled.recv_timeout(TIMEOUT).unwrap();
                git_state::ON_SCAN.set(Some(Box::new(|| {})));
            })));
            dm::check_applied_response_launch(root).unwrap();
            assert!(
                git_state::ON_SCAN.take().is_none(),
                "must re-inspect after racing publication"
            );
        });
        ready.recv_timeout(TIMEOUT).unwrap();
        // Git holds the actual index lock until stdin reaches EOF.
        let mut writer = Command::new("git")
            .current_dir(&f.worker)
            .args(["update-index", "--index-info"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while !lock.exists() {
            assert!(writer.try_wait().unwrap().is_none() && start.elapsed() < TIMEOUT);
            std::thread::sleep(Duration::from_millis(10));
        }
        let err = dm::check_applied_response_launch(root).unwrap_err();
        assert!(err.to_string().contains("index.lock"), "{err}");
        let waiting = observation(&f);
        assert!(waiting.blocks_launch);
        assert_eq!(waiting.status, "waiting_resource");
        assert!(lock.exists());
        assert!(writer.wait().unwrap().success());
        assert!(!lock.exists());
        release.send(()).unwrap();
        first.join().unwrap();
    });
    assert_eq!(observation(&f).status, "ready");
}

#[test]
fn repeated_competing_observations_return_explicit_resource_wait() {
    fn compete(root: PathBuf, evidence: PathBuf, n: usize) {
        git_state::ON_SCAN.set(Some(Box::new(move || {
            // Publish through the real observer, including its decision journal entry.
            let original = std::fs::read(&evidence).unwrap();
            if n % 2 == 1 {
                std::fs::write(&evidence, "operator edit").unwrap();
            }
            dm::refresh_supervised_resume(&root).unwrap();
            if n % 2 == 1 {
                std::fs::write(&evidence, original).unwrap();
            }
            if n < 3 {
                compete(root, evidence, n + 1);
            }
        })));
    }
    let f = ready();
    let root = f.root.path();
    compete(root.to_owned(), f.worker.join("evidence.txt"), 1);
    let err = dm::check_applied_response_launch(root).unwrap_err();
    assert!(
        matches!(
            err,
            crate::MaccError::Coordinator {
                code: "resume_observation_changed",
                ..
            }
        ),
        "{err}"
    );
    assert!(git_state::ON_SCAN.take().is_none());
    dm::check_applied_response_launch(root).unwrap();
}

#[path = "supersession_tests.rs"]
mod supersession_tests;
