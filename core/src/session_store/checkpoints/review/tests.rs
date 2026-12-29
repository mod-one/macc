use super::*;
use std::process::Command;

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn fixture() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-b", "main"]);
    git(root, &["config", "user.name", "Review test"]);
    git(root, &["config", "user.email", "review@example.invalid"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    std::fs::write(root.join("code.txt"), "initial\n").unwrap();
    git(root, &["add", "code.txt"]);
    git(root, &["commit", "-qm", "Initial"]);
    let revision = String::from_utf8(git(root, &["rev-parse", "HEAD"])).unwrap();
    (dir, revision.trim().into())
}

#[test]
fn shows_committed_staged_unstaged_and_untracked_without_writing() {
    let (dir, revision) = fixture();
    let root = dir.path();
    std::fs::write(root.join("committed.txt"), "committed change\n").unwrap();
    git(root, &["add", "committed.txt"]);
    git(root, &["commit", "-qm", "Retained commit"]);
    std::fs::write(root.join("code.txt"), "staged change\n").unwrap();
    std::fs::write(root.join("binary.dat"), [0, 1, 2, 3]).unwrap();
    git(root, &["add", "code.txt", "binary.dat"]);
    // The total HEAD diff is empty for code.txt, but the index still changed.
    std::fs::write(root.join("code.txt"), "initial\n").unwrap();
    std::fs::write(root.join("notes.txt"), "UNTRACKED_CONTENT_MUST_NOT_BE_READ").unwrap();
    std::fs::write(root.join("worktree.prd.json"), "private task projection").unwrap();
    std::fs::create_dir(root.join(".macc")).unwrap();
    std::fs::write(root.join(".macc/private.txt"), "private runtime").unwrap();
    let index = std::fs::read(root.join(".git/index")).unwrap();
    let head = git(root, &["rev-parse", "HEAD"]);
    let output = worktree_diff(root, &revision).unwrap();
    assert!(output.contains("+committed change"));
    assert!(output.contains("-initial\n+staged change"));
    assert!(output.contains("-staged change\n+initial"));
    assert!(output.contains("Binary files"));
    assert!(output.contains("\"notes.txt\""));
    assert!(!output.contains("UNTRACKED_CONTENT_MUST_NOT_BE_READ"));
    assert!(!output.contains("private.txt"));
    assert!(!output.contains("\"worktree.prd.json\""));
    assert!(output.contains("NOT the previous checkpoint's dirty bytes"));
    assert_eq!(std::fs::read(root.join(".git/index")).unwrap(), index);
    assert_eq!(git(root, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        std::fs::read_to_string(root.join("code.txt")).unwrap(),
        "initial\n"
    );
    assert!(!root.join(".git/index.lock").exists());
}

#[test]
fn large_patches_and_path_lists_are_bounded_and_labeled() {
    let (dir, revision) = fixture();
    std::fs::write(
        dir.path().join("code.txt"),
        "long changed line\n".repeat(10_000),
    )
    .unwrap();
    let output = worktree_diff(dir.path(), &revision).unwrap();
    assert!(output.contains("[TRUNCATED:"));
    assert!(output.len() < BYTE_LIMIT * 2);
    assert!(output.lines().count() < LINE_LIMIT + 30);
    let mut paths = String::new();
    section(
        &mut paths,
        "Paths",
        Capture {
            bytes: b"complete\0partial".to_vec(),
            truncated: true,
        },
        true,
    );
    assert!(paths.contains("\"complete\""));
    assert!(!paths.contains("partial"));
    assert!(paths.contains("TRUNCATED"));
}

#[test]
fn terminal_controls_and_multiline_filenames_cannot_spoof_the_view() {
    let mut output = String::new();
    section(
        &mut output,
        "Patch",
        Capture {
            bytes: b"+\x1b[2Jnew\rhidden\n".to_vec(),
            truncated: false,
        },
        false,
    );
    assert!(output.contains("+\\u{1b}[2Jnew\\rhidden"));
    assert!(!output.contains('\x1b'));
    section(
        &mut output,
        "Paths",
        Capture {
            bytes: b"name\nwith\tescape\x1b\0".to_vec(),
            truncated: false,
        },
        true,
    );
    assert!(output.contains("\"name\\nwith\\tescape\\u{1b}\""));
}

#[cfg(unix)]
#[test]
fn external_diff_textconv_and_fsmonitor_are_not_executed() {
    let (dir, revision) = fixture();
    let root = dir.path();
    let script = root.join("unsafe-helper");
    std::fs::write(&script, "echo invoked > helper-ran\necho unsafe-output\n").unwrap();
    let helper = format!("sh {}", script.display());
    git(root, &["config", "diff.external", &helper]);
    git(root, &["config", "diff.unsafe.textconv", &helper]);
    git(root, &["config", "core.fsmonitor", &helper]);
    std::fs::write(root.join(".gitattributes"), "code.txt diff=unsafe\n").unwrap();
    std::fs::write(root.join("code.txt"), "safe patch\n").unwrap();
    let output = worktree_diff(root, &revision).unwrap();
    assert!(output.contains("+safe patch"));
    assert!(!output.contains("unsafe-output"));
    assert!(!root.join("helper-ran").exists());
}

#[test]
fn known_secrets_are_redacted_in_patch_paths_and_diagnostics() {
    let tokens = [
        "AKIA1234567890123456",
        "sk-proj-123456789012345678901234",
        "ghp_123456789012345678901234567890123456",
    ];
    let mut output = String::new();
    for token in tokens {
        section(
            &mut output,
            "Patch",
            Capture {
                bytes: format!("-old={token}\n+new={token}\n").into_bytes(),
                truncated: false,
            },
            false,
        );
        section(
            &mut output,
            "Untracked paths",
            Capture {
                bytes: format!("{token}.txt\0").into_bytes(),
                truncated: false,
            },
            true,
        );
        assert_eq!(
            safe_text(&format!("error: {token}\x1b")),
            "error: [REDACTED]\\u{1b}"
        );
        assert!(!output.contains(token));
    }
    assert_eq!(output.matches("[REDACTED]").count(), 9);
    assert!(output.contains("-old=[REDACTED]\n+new=[REDACTED]"));
    assert!(output.contains("\"[REDACTED].txt\""));
}

#[test]
fn invalid_or_missing_revision_is_an_error_not_an_empty_diff() {
    let (dir, _) = fixture();
    assert!(worktree_diff(dir.path(), "--output=forbidden").is_err());
    assert!(worktree_diff(dir.path(), &"0".repeat(40)).is_err());
}

#[test]
fn resolved_worker_preview_stays_read_only_and_rejects_stale_digest() {
    let (dir, id, _) = super::super::recovery::tests::setup();
    let root = dir.path();
    let before = reconcile(root, &id, None).unwrap();
    let worker = Path::new(before["current"]["worktree"].as_str().unwrap());
    assert!(worker.ends_with("worker-01"));
    let old_sha = before["current_sha256"].as_str().unwrap();
    std::fs::write(worker.join("code.txt"), "external edit\n").unwrap();
    assert!(diff(root, &id, old_sha)
        .unwrap_err()
        .to_string()
        .contains("preview again"));
    let before = reconcile(root, &id, None).unwrap();
    let sha = before["current_sha256"].as_str().unwrap();
    let output = diff(root, &id, sha).unwrap();
    assert!(output.contains("worker-01"));
    assert!(output.contains("+external edit"));
    let after = reconcile(root, &id, None).unwrap();
    assert_eq!(after["current_sha256"], before["current_sha256"]);
    assert_eq!(after["previous"], before["previous"]);
    assert_eq!(after["applied"], false);
}
