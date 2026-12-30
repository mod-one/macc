//! Exercise the real CLI without a terminal, including closed stdin and Cargo's environment.
use super::{command, fixture, CoordinatorStorage, MACC};
use macc_core::{
    ops_motif::failure::{apply_failure_action, FailureAction},
    ProjectPaths,
};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Output, Stdio},
};

fn run(root: &Path, args: &[&str], input: Option<&[u8]>, cargo_env: bool) -> Output {
    let mut cmd = command(root, MACC);
    cmd.arg("failure")
        .args(args)
        .env_remove("CARGO_MANIFEST_DIR");
    if cargo_env {
        cmd.env("CARGO_MANIFEST_DIR", root);
    }
    let Some(input) = input else {
        return cmd.stdin(Stdio::null()).output().unwrap();
    };
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn failure_actions_need_explicit_answers_and_a_current_failure() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    let initial = db.load_snapshot().unwrap();
    let log = root.join(".macc/log/ops.jsonl");
    let before = fs::read(&log).ok();
    for action in ["retry", "salvage", "abandon", "restore"] {
        let out = run(root, &[action, "B"], Some(b"yes\nyes\n"), true);
        assert!(!out.status.success(), "{out:?}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("[y/N]"));
        assert_eq!(db.load_snapshot().unwrap().registry, initial.registry);
    }
    // A retry must still respect the retained E902 guard.
    assert!(!run(root, &["retry", "A"], Some(b"yes\n"), false)
        .status
        .success());
    let mut eligible = initial;
    let runtime = &mut eligible.registry.tasks[0].task_runtime;
    runtime.last_error_code = Some("E601".into());
    runtime.completion_kind = None;
    db.save_snapshot(&eligible).unwrap();
    for args in [
        &["retry", "A"][..],
        &["retry", "A", "--tool", "codex"],
        &["salvage", "A"],
        &["abandon", "A"],
    ] {
        for (answer, cargo) in [
            (None, false),
            (None, true),
            (Some(b"no\n".as_slice()), false),
            (Some(b"\n"), true),
            (Some(b"maybe\n"), false),
        ] {
            let out = run(root, args, answer, cargo);
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && text.contains("Cancelled"),
                "{out:?}"
            );
            assert_eq!(text.matches("[y/N]").count(), 1);
            assert_eq!(db.load_snapshot().unwrap().registry, eligible.registry);
        }
    }
    for answer in ["yes\n", "yes\nno\n"] {
        let out = run(root, &["abandon", "A"], Some(answer.as_bytes()), false);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout)
                .matches("[y/N]")
                .count(),
            2
        );
        assert_eq!(db.load_snapshot().unwrap().registry, eligible.registry);
    }
    assert_eq!(fs::read(&log).ok(), before);

    for (action, state) in [
        ("retry", "todo"),
        ("salvage", "changes_requested"),
        ("abandon", "abandoned"),
    ] {
        // Reset only the fixture tasks on the latest registry revision. Each
        // accepted CLI action invalidates the previous full snapshot.
        let mut current = db.load_snapshot().unwrap();
        current.registry.tasks.clone_from(&eligible.registry.tasks);
        db.save_snapshot(&current).unwrap();
        let mut args = vec![action, "A"];
        if action == "retry" {
            args.extend(["--tool", "codex"]);
        }
        let answer = if action == "abandon" {
            "yes\nY\n"
        } else {
            "y\n"
        };
        let out = run(root, &args, Some(answer.as_bytes()), false);
        assert!(out.status.success(), "{out:?}");
        assert!(matches!(
            db.save_snapshot(&current),
            Err(macc_core::MaccError::Coordinator {
                code: macc_core::coordinator_storage::operator::STALE,
                ..
            })
        ));
        let snapshot = db.load_snapshot().unwrap();
        let task = snapshot.registry.find_task("A").unwrap();
        assert_eq!(task.state, state);
        if action == "retry" {
            assert_eq!(task.tool.as_deref(), Some("codex"));
        }
        assert!(snapshot.registry.find_task("B").unwrap().is_merged());
        assert!(fs::read_to_string(&log)
            .unwrap()
            .contains(&format!("cli failure {action}")));
    }
}

#[test]
fn consent_cannot_cross_a_reassignment_or_merge_during_the_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    let paths = ProjectPaths::from_root(root);
    let original = db.load_snapshot().unwrap();
    for state in ["blocked", "merged"] {
        db.save_snapshot(&original).unwrap();
        let mut changed = db.load_snapshot().unwrap();
        let a = changed.registry.find_task_mut("A").unwrap();
        a.state = state.into();
        a.task_runtime.claim_id = Some("new-attempt".into());
        let mut prompts = 0;
        let result = apply_failure_action(&paths, "A", FailureAction::Abandon, |_| {
            prompts += 1;
            if prompts == 2 {
                db.save_snapshot(&changed).unwrap();
            }
            Ok(true)
        });
        assert_eq!(prompts, 2);
        assert!(result.is_err());
        assert_eq!(db.load_snapshot().unwrap().registry, changed.registry);
    }
}

#[test]
fn cli_retry_preserves_a_held_fix_until_the_limit_is_restored() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    let paths = ProjectPaths::from_root(root);
    let set_limit = |limit| {
        let mut config = macc_core::load_canonical_config(&paths.config_path).unwrap();
        config
            .automation
            .coordinator
            .as_mut()
            .unwrap()
            .max_review_cycles = Some(limit);
        macc_core::save_canonical_config(&paths, &config).unwrap();
    };
    set_limit(1);
    let mut snapshot = db.load_snapshot().unwrap();
    let rt = &mut snapshot.registry.find_task_mut("A").unwrap().task_runtime;
    rt.completion_kind = None;
    rt.current_phase = Some("fix".into());
    rt.review_cycles = Some(2);
    rt.set_last_error_details("E901", "review_budget", "correction blocked");
    db.save_snapshot(&snapshot).unwrap();
    let before = db.load_snapshot().unwrap().registry;
    let out = run(
        root,
        &["retry", "A", "--tool", "other"],
        Some(b"yes\n"),
        false,
    );
    assert!(!out.status.success(), "{out:?}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("[y/N]"));
    assert_eq!(db.load_snapshot().unwrap().registry, before);
    set_limit(2);
    let out = run(root, &["retry", "A"], Some(b"yes\n"), false);
    assert!(out.status.success(), "{out:?}");
    let after = db.load_snapshot().unwrap().registry;
    let resumed = after.find_task("A").unwrap();
    assert_eq!(resumed.state, "changes_requested");
    assert_eq!(resumed.current_phase(), "fix");
    assert_eq!(resumed.worktree, before.find_task("A").unwrap().worktree);
    assert_eq!(
        resumed.task_runtime.claim_id.as_deref(),
        Some("retained-dev")
    );
    assert_eq!(resumed.task_runtime.review_cycles, Some(2));
}
