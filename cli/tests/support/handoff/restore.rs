use super::{command, fixture, git, CoordinatorStorage, MACC};
use macc_core::coordinator::repair_handoff::{reconcile, restore::restore_task};
use macc_core::ProjectPaths;
use std::{fs, io::Write, path::Path, process::Stdio};

fn cli(root: &Path, id: &str, input: &[u8]) -> std::process::Output {
    let mut child = command(root, MACC)
        .args(["failure", "restore", id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut writer = child.stdin.take().unwrap();
    writer.write_all(input).unwrap();
    drop(writer);
    child.wait_with_output().unwrap()
}

#[test]
fn task_restore_only_uses_the_bound_git_backup_and_keeps_project_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    let worker = root.join(".macc/worktree/worker-01");
    let marker = "audit-marker.txt";
    let backup = root.join(".macc/backups/20991231-000000");
    fs::create_dir_all(&backup).unwrap();
    fs::write(backup.join(marker), "older").unwrap();
    fs::write(root.join(marker), "root-in-progress").unwrap();
    fs::write(worker.join(marker), "task-in-progress").unwrap();

    for id in ["missing", "B", "A"] {
        let out = cli(root, id, b"");
        assert!(!out.status.success(), "{out:?}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("[y/N]"));
        assert_eq!(
            fs::read_to_string(root.join(marker)).unwrap(),
            "root-in-progress"
        );
        assert_eq!(
            fs::read_to_string(worker.join(marker)).unwrap(),
            "task-in-progress"
        );
    }
    let snapshot = db.load_snapshot().unwrap();
    let task = snapshot.registry.find_task("A").unwrap();
    let head = reconcile(root, task, task.branch().unwrap()).unwrap();
    fs::write(worker.join(marker), "changed").unwrap();
    fs::write(worker.join("code.txt"), "new stage").unwrap();
    git(&worker, &["add", "code.txt"]);
    fs::write(worker.join("code.txt"), "new content").unwrap();
    fs::remove_file(worker.join("capture-1")).unwrap();

    for input in [b"".as_slice(), b"no\n", b"yes\n", b"yes\nno\n"] {
        let out = cli(root, "A", input);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && text.contains("Restore cancelled"),
            "{out:?}"
        );
        assert!(
            text.contains("retained-dev") && text.contains("worker-01") && text.contains(marker)
        );
        assert_eq!(git(&worker, &["show", ":code.txt"]), "new stage");
        assert_eq!(fs::read_to_string(worker.join(marker)).unwrap(), "changed");
    }
    let out = cli(root, "A", b"yes\nyes\n");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    let undo = text
        .split_once("Previous work preserved at ")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap();
    assert_eq!(
        git(&worker, &["show", &format!("{undo}:code.txt")]),
        "new content"
    );
    assert_eq!(
        git(&worker, &["show", &format!("{undo}-index:code.txt")]),
        "new stage"
    );
    assert_eq!(
        git(&worker, &["show", &format!("{undo}:{marker}")]),
        "changed"
    );
    assert_eq!(
        fs::read_to_string(root.join(marker)).unwrap(),
        "root-in-progress"
    );
    assert_eq!(
        fs::read_to_string(worker.join(marker)).unwrap(),
        "task-in-progress"
    );
    assert_eq!(
        fs::read_to_string(worker.join("capture-1")).unwrap(),
        "evidence 1"
    );
    assert_eq!(
        fs::read_to_string(worker.join("code.txt")).unwrap(),
        "unfinished retained correction"
    );
    assert_eq!(
        git(&worker, &["show", ":code.txt"]),
        "staged retained correction"
    );
    assert_eq!(git(&worker, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        db.load_snapshot()
            .unwrap()
            .registry
            .find_task("A")
            .unwrap()
            .state,
        "blocked"
    );
}

#[test]
fn restore_rejects_reassignment_activity_and_changes_during_confirmation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    let paths = ProjectPaths::from_root(root);
    let worker = root.join(".macc/worktree/worker-01");
    let original = db.load_snapshot().unwrap();
    let task = original.registry.find_task("A").unwrap();
    reconcile(root, task, task.branch().unwrap()).unwrap();
    fs::write(worker.join("code.txt"), "changed").unwrap();
    let refused = |_: &str| panic!("ineligible restore was offered");
    for reason in ["claim", "active", "pid", "branch", "root", "duplicate"] {
        let mut current = db.load_snapshot().unwrap();
        let a = current.registry.find_task_mut("A").unwrap();
        match reason {
            "claim" => a.task_runtime.claim_id = None,
            "active" => a.state = "in_progress".into(),
            "pid" => a.task_runtime.pid = Some(std::process::id().into()),
            "branch" => a.worktree.as_mut().unwrap().branch = Some("main".into()),
            "root" => a.worktree.as_mut().unwrap().worktree_path = Some(root.display().to_string()),
            _ => current.registry.find_task_mut("B").unwrap().worktree = task.worktree.clone(),
        }
        db.save_snapshot(&current).unwrap();
        assert!(restore_task(&paths, "A", refused).is_err(), "{reason}");
        db.save_snapshot(&original).unwrap();
    }
    let mut confirmed = false;
    let result = restore_task(&paths, "A", |_| {
        confirmed = true;
        let mut changed = db.load_snapshot().unwrap();
        changed
            .registry
            .find_task_mut("A")
            .unwrap()
            .task_runtime
            .claim_id = Some("replacement".into());
        db.save_snapshot(&changed).unwrap();
        Ok(true)
    });
    assert!(confirmed && result.is_err());
    assert_eq!(
        fs::read_to_string(worker.join("code.txt")).unwrap(),
        "changed"
    );
    db.save_snapshot(&original).unwrap();
    assert!(restore_task(&paths, "A", |_| {
        fs::write(worker.join("code.txt"), "edited during preview").unwrap();
        Ok(true)
    })
    .is_err());
    assert_eq!(
        fs::read_to_string(worker.join("code.txt")).unwrap(),
        "edited during preview"
    );
    let refs = git(
        &worker,
        &["for-each-ref", "--format=%(refname)", "refs/macc/recovery/"],
    );
    let index = refs.lines().find(|r| r.ends_with("-index")).unwrap();
    git(&worker, &["update-ref", index, "HEAD"]);
    assert!(restore_task(&paths, "A", refused).is_err());
}
