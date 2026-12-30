//! Exercise the real read-only inspection against a retained E902 worker.
use super::{command, fixture, git, CoordinatorStorage, MACC};
use std::{fs, path::Path, process::Output};

fn inspect(root: &Path, task: &str) -> Output {
    command(root, MACC)
        .args(["failure", "inspect-diff", task])
        .output()
        .unwrap()
}

fn report(root: &Path) -> String {
    let output = inspect(root, "A");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn lists_retained_evidence_even_after_all_tracked_changes_are_committed() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    let worker = root.join(".macc/worktree/worker-01");
    let index = git(
        &worker,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    );
    let snapshot = db.load_snapshot().unwrap();
    let marker = "000-evidence\n\t\"\x1b.bin";
    fs::write(worker.join(marker), b"\0PRIVATE_UNTRACKED").unwrap();
    fs::write(worker.join("tracked-1"), b"\0PRIVATE_BINARY").unwrap();
    // Check an ignored path that would sort before the preview cutoff.
    let exclude = git(
        &worker,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ],
    );
    // The handoff fixture also creates a local contract. Match the incident's
    // ignore policy and check the independent Git count before invoking MACC.
    fs::write(exclude, "/000-ignored\n/worktree.prd.json\n").unwrap();
    fs::write(worker.join("000-ignored"), "ignored").unwrap();
    let others = git(&worker, &["ls-files", "-o", "--exclude-standard", "-z"]);
    assert_eq!(others.split_terminator('\0').count(), 1937);
    let index_before = fs::read(&index).unwrap();
    let first = report(root);
    assert_eq!(fs::read(&index).unwrap(), index_before);
    assert!(first.contains("Tracked changes: 32\n"), "{first}");
    assert!(first.contains("+staged retained correction"));
    assert!(first.contains("+unfinished retained correction"));
    assert!(first.contains("Binary files"));
    assert!(!first.contains("PRIVATE_BINARY"));

    git(&worker, &["commit", "-qam", "Commit tracked changes only"]);
    let index_before = fs::read(&index).unwrap();
    let second = report(root);
    assert_eq!(fs::read(&index).unwrap(), index_before);
    assert!(second.contains("Tracked changes: 0\n"));
    assert!(!second.contains("diff --git"));
    for view in [&first, &second] {
        assert!(view.contains("Untracked files: 1937\n"), "{view}");
        assert!(view.contains(r#""000-evidence\n\t\"\x1b.bin""#));
        assert!(view.contains("[1897 more names omitted]"));
        assert!(!view.contains("No local changes"));
        assert!(!view.contains("PRIVATE_UNTRACKED"));
        assert!(!view.contains("000-ignored"));
        assert!(!view.contains('\x1b'));
        assert!(view.contains("Untracked and binary contents omitted"));
    }
    assert_eq!(db.load_snapshot().unwrap(), snapshot);
    assert_eq!(
        fs::read(worker.join(marker)).unwrap(),
        b"\0PRIVATE_UNTRACKED"
    );
    fs::remove_file(worker.join(marker)).unwrap();
    for i in 0..1936 {
        fs::remove_file(worker.join(format!("capture-{i}"))).unwrap();
    }
    // A caller's Git index must not be used to inspect another checkout.
    let clean = report(root);
    assert!(clean.contains("Untracked files: 0\n"));
    assert!(clean.contains("No local changes found in worktree."));
    let foreign = command(root, MACC)
        .env("GIT_INDEX_FILE", root.join(".git/index"))
        .args(["failure", "inspect-diff", "A"])
        .output()
        .unwrap();
    assert!(foreign.status.success(), "{foreign:?}");
    assert_eq!(foreign.stdout, clean.as_bytes());

    // Report byte names losslessly and never imply a shortened name is complete.
    use std::os::unix::ffi::OsStrExt;
    fs::write(worker.join(std::ffi::OsStr::from_bytes(b"bad-\xff")), "").unwrap();
    fs::write(worker.join("x".repeat(241)), "").unwrap();
    let unusual = report(root);
    assert!(unusual.contains(r#""bad-\xff""#), "{unusual}");
    assert!(unusual.contains("[name truncated]"));
}

#[test]
fn missing_or_mismatched_worker_never_reads_project_diff() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    fs::write(root.join("code.txt"), "PRIVATE_ROOT").unwrap();
    let refused = |id| {
        let out = inspect(root, id);
        assert!(!out.status.success(), "{out:?}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("PRIVATE_ROOT"));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("PRIVATE_ROOT"));
    };
    refused("missing");
    refused("B");
    let mut snapshot = db.load_snapshot().unwrap();
    snapshot
        .registry
        .find_task_mut("A")
        .unwrap()
        .ensure_worktree()
        .branch = Some("main".into());
    db.save_snapshot(&snapshot).unwrap();
    refused("A");
    snapshot
        .registry
        .find_task_mut("A")
        .unwrap()
        .ensure_worktree()
        .worktree_path = Some(root.display().to_string());
    db.save_snapshot(&snapshot).unwrap();
    refused("A");
}
