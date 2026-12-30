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
        ("abandon", "abandoned"),
        ("salvage", "blocked"),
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

#[test]
fn salvaged_worker_survives_sync_advance_and_restart_until_reviewed_release() {
    use macc_core::coordinator::engine::build_advance_actions;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    let worker = root.join(".macc/worktree/worker-01");
    let files = || {
        (
            fixture::git(&worker, &["rev-parse", "HEAD"]),
            fixture::git(&worker, &["diff", "--cached", "--binary"]),
            fixture::git(&worker, &["diff", "--binary"]),
            fixture::git(&worker, &["status", "--short", "-uall"]),
            fs::read(worker.join("worktree.prd.json")).unwrap(),
        )
    };
    let before = files();
    let original = db.load_snapshot().unwrap().registry;
    let a = original.find_task("A").unwrap();
    let yes = Some(&b"yes\n"[..]);
    let out = run(root, &["salvage", "A"], yes, false);
    assert!(out.status.success(), "{out:?}");
    let held = db.load_snapshot().unwrap();
    let task = held.registry.find_task("A").unwrap();
    let hold = task.task_runtime.manual_review_hold.as_ref().unwrap();
    assert_eq!(hold.reason, "Acceptance incomplete");
    assert_eq!(hold.binding["claim"], "retained-dev");
    assert_eq!(hold.binding["worktree"]["branch"], a.branch().unwrap());
    let show = run(root, &["show", "A"], None, false);
    assert!(show.status.success(), "{show:?}");
    assert!(String::from_utf8_lossy(&show.stdout)
        .contains(&format!("failure release A --hold {}", hold.id)));
    let verify = || {
        let reg = db.load_snapshot().unwrap().registry;
        let current = reg.find_task("A").unwrap();
        assert_eq!(current.state, "blocked");
        assert_eq!(current.worktree, a.worktree);
        assert_eq!(
            current.task_runtime.last_error_code.as_deref(),
            Some("E902")
        );
        assert_eq!(current.task_runtime.claim_id, a.task_runtime.claim_id);
        assert_eq!(current.task_runtime.manual_review_hold.as_ref(), Some(hold));
        assert!(!macc_core::supervisor::incident::repair_candidate(current));
        let actions = build_advance_actions(
            &reg.to_value().unwrap(),
            &Default::default(),
            "2026-12-29T10:00:00Z",
            Some(1),
            &Default::default(),
            true,
        )
        .unwrap();
        assert!(actions.is_empty(), "{actions:?}");
        assert!(!root.join(".macc/launches").exists());
    };
    verify();
    let mut stale = held.clone();
    stale
        .registry
        .find_task_mut("A")
        .unwrap()
        .task_runtime
        .manual_review_hold = None;
    assert!(db.save_snapshot(&stale).is_err());
    for action in ["retry", "salvage", "abandon", "restore"] {
        let out = run(root, &[action, "A"], Some(b"yes\nyes\n"), false);
        assert!(!out.status.success(), "{out:?}");
    }
    for action in ["sync", "advance"] {
        let out = command(root, MACC)
            .args(["coordinator", action])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        verify();
    }
    // The local provider exits immediately if a regression dispatches A.
    fs::write(root.join(".macc/finish"), "").unwrap();
    let out = command(root, MACC)
        .args(["coordinator", "run", "--no-client", "--no-supervisor"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    super::wait(root, "restart to record the manual stop", || {
        db.get_latest_coordinator_run()
            .unwrap()
            .is_some_and(|run| run.run_id.starts_with("queue-") && run.status == "blocked")
    });
    verify();
    assert_eq!(files(), before);

    let release = |id: &str, evidence: &str, input| {
        run(
            root,
            &["release", "A", "--hold", id, "--evidence", evidence],
            input,
            false,
        )
    };
    assert!(!release("stale", "reviewed", yes).status.success());
    assert!(!release(&hold.id, "  ", yes).status.success());
    for input in [None, Some(&b"no\n"[..])] {
        let out = release(&hold.id, "reviewed", input);
        assert!(out.status.success(), "{out:?}");
        verify();
    }
    let out = release(&hold.id, "checked staged and local edits", yes);
    assert!(out.status.success(), "{out:?}");
    let reg = db.load_snapshot().unwrap().registry;
    let released = reg.find_task("A").unwrap();
    assert!(!released.manual_review_held());
    assert_eq!(released.state, "blocked");
    assert_eq!(released.worktree, a.worktree);
    let mut rt = released.task_runtime.clone();
    let proof = rt.extra.remove("last_manual_review").unwrap();
    assert_eq!(proof["hold"]["id"], hold.id);
    assert_eq!(proof["evidence"], "checked staged and local edits");
    assert_eq!(rt, a.task_runtime);
    assert!(!release(&hold.id, "replay", yes).status.success());
    assert_eq!(files(), before);
}
