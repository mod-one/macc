//! Exercise Web requests and the native plan against the same persisted registry.
use super::{registry_writer_tests::post, *};
use axum::{http::StatusCode, Router};
use macc_core::{
    config::CoordinatorConfig,
    coordinator::{
        control_plane::advance_tasks_native,
        engine::{build_advance_actions, AdvanceTaskAction},
        runtime::CoordinatorRunState,
    },
};
use serde_json::json;

struct Case {
    dir: tempfile::TempDir,
    store: SqliteStorage,
    app: Router,
    cfg: CoordinatorConfig,
}

impl Case {
    fn new(limit: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(dir.path());
        let store = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let mut cfg = CoordinatorConfig::default();
        cfg.phases.testing.enabled = true;
        cfg.phases.review.enabled = true;
        cfg.max_review_cycles = Some(limit);
        fs::create_dir_all(dir.path().join(".macc/state")).unwrap();
        Self::write_config(dir.path(), &cfg);
        let mut snapshot = CoordinatorSnapshot::empty();
        snapshot.registry = TaskRegistry::from_value(&json!({"tasks":[{
            "id":"A","state":"in_progress","tool":"fixture",
            "worktree":{"branch":"candidate","base_branch":"main","worktree_path":dir.path()},
            "task_runtime":{"claim_id":"owner","status":"phase_done","current_phase":"dev"}
        }]}))
        .unwrap();
        store.save_snapshot(&snapshot).unwrap();
        let app = build_web_router(test_web_state(
            dir.path(),
            Arc::new(TestEngine::with_fixtures()),
            WebAssetsMode::Embedded,
        ));
        Self {
            dir,
            store,
            app,
            cfg,
        }
    }

    fn write_config(root: &std::path::Path, cfg: &CoordinatorConfig) {
        let mut config = CanonicalConfig::default();
        config.automation.coordinator = Some(cfg.clone());
        fs::write(
            ProjectPaths::from_root(root).config_path,
            config.to_yaml().unwrap(),
        )
        .unwrap();
    }

    fn set(&self, edit: impl FnOnce(&mut Task)) {
        let mut snapshot = self.store.load_snapshot().unwrap();
        edit(snapshot.registry.find_task_mut("A").unwrap());
        self.store.save_snapshot(&snapshot).unwrap();
    }

    fn task(&self) -> Task {
        self.store.load_snapshot().unwrap().registry.tasks.remove(0)
    }

    fn plan(&self, configured: bool) -> Vec<AdvanceTaskAction> {
        let registry = self
            .store
            .load_snapshot()
            .unwrap()
            .registry
            .to_value()
            .unwrap();
        let phases = if configured {
            self.cfg.phases.clone()
        } else {
            Default::default()
        };
        build_advance_actions(
            &registry,
            &Default::default(),
            "2026-12-29T10:00:00Z",
            self.cfg.max_review_cycles,
            &phases,
            true,
        )
        .unwrap()
    }

    async fn request(&self, action: &str, expected: StatusCode) {
        let (status, body) = post(self.app.clone(), &format!("A/{action}"), json!({})).await;
        assert_eq!(status, expected, "{action}: {body}");
    }

    async fn refused(&self) {
        let before = self.store.load_snapshot().unwrap().registry;
        for action in ["run-testing", "run-review"] {
            self.request(action, StatusCode::CONFLICT).await;
            assert_eq!(self.store.load_snapshot().unwrap().registry, before);
        }
    }

    async fn advance(&self, state: &mut CoordinatorRunState) {
        advance_tasks_native(
            self.dir.path(),
            &Default::default(),
            Some(&self.cfg),
            None,
            1,
            state,
            None,
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn phase_requests_cannot_erase_retained_failures_or_pending_corrections() {
    let c = Case::new(1);
    c.set(|a| {
        a.state = "blocked".into();
        a.task_runtime.set_status(RuntimeStatus::Failed);
        a.task_runtime.completion_kind = Some("error_with_changes".into());
        a.task_runtime.last_error_code = Some("E902".into());
    });
    c.request("retry", StatusCode::BAD_REQUEST).await;
    c.refused().await;
    assert!(c.plan(true).is_empty() && c.plan(false).is_empty());

    for state in [
        "merged",
        "abandoned",
        "changes_requested",
        "todo",
        "claimed",
        "queued",
        "pr_open",
    ] {
        let c = Case::new(1);
        c.set(|a| a.state = state.into());
        c.refused().await;
        if state == "changes_requested" {
            assert!(matches!(
                c.plan(true).as_slice(),
                [AdvanceTaskAction::RunPhase { mode: "fix", .. }]
            ));
        }
    }
    let c = Case::new(1);
    for status in [
        RuntimeStatus::Running,
        RuntimeStatus::Dispatched,
        RuntimeStatus::WaitingForUser,
        RuntimeStatus::Paused,
    ] {
        c.set(|a| a.task_runtime.set_status(status));
        c.refused().await;
    }
}

#[cfg(unix)]
fn runner(c: &Case) {
    use std::os::unix::fs::PermissionsExt;
    let root = c.dir.path();
    run_git_ok(root, &["init", "-q", "-b", "main"]);
    run_git_ok(root, &["config", "user.name", "Phase fixture"]);
    run_git_ok(root, &["config", "user.email", "fixture@example.invalid"]);
    fs::write(root.join(".gitignore"), "/.macc/\n").unwrap();
    run_git_ok(root, &["add", ".gitignore"]);
    run_git_ok(root, &["commit", "-qm", "baseline"]);
    run_git_ok(root, &["switch", "-qc", "candidate"]);
    fs::write(root.join("source"), "candidate\n").unwrap();
    run_git_ok(root, &["add", "source"]);
    run_git_ok(root, &["commit", "-qm", "candidate"]);
    let script = root.join(".macc/phase.sh");
    fs::write(&script,r#"#!/bin/sh
set -eu
echo "$MACC_SESSION_PHASE" >> .macc/invocations
case "$MACC_SESSION_PHASE" in
  fix) echo correction >>source; git commit -qam correction; echo 'MACC_TASK_RESULT: success_with_changes' ;;
  test) if test -f .macc/fail; then echo failed-test; exit 1; fi ;;
  review) echo 'REVIEW_VERDICT: CHANGES_REQUESTED' ;;
  *) exit 2 ;;
esac
"#).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        root.join(".macc/tool.json"),
        json!({"id":"fixture","performer":{"runner":script,"session":{"enabled":false}}})
            .to_string(),
    )
    .unwrap();
    fs::write(root.join(".macc/state/coordinator.ipc.addr"), "127.0.0.1:9").unwrap();
}

#[cfg(unix)]
async fn execute(c: &Case, expected: &str) {
    let mut driver = CoordinatorRunState::new();
    let source = match expected {
        "fix" => "changes_requested",
        "test" => "in_progress",
        "review" => "testing",
        _ => unreachable!(),
    };
    c.advance(&mut driver).await;
    let launched = c.task();
    assert_eq!(launched.state, source);
    assert_eq!(launched.current_phase(), expected);
    tokio::time::timeout(Duration::from_secs(15), async {
        while c.task().state == source {
            tokio::time::sleep(Duration::from_millis(20)).await;
            c.advance(&mut driver).await;
        }
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn lowered_limit_keeps_the_fix_until_restoration_then_tests_without_another_review() {
    let mut c = Case::new(1);
    runner(&c);
    c.set(|a| {
        a.state = "blocked".into();
        let rt = &mut a.task_runtime;
        rt.set_status(RuntimeStatus::Failed);
        rt.current_phase = Some("fix".into());
        rt.review_cycles = Some(2);
        rt.last_error = Some("review limit reduced".into());
        rt.set_last_error_details("E901", "review_budget", "review limit reduced");
    });
    c.refused().await;
    assert!(c.plan(true).is_empty() && c.plan(false).is_empty());
    c.cfg.max_review_cycles = Some(2);
    Case::write_config(c.dir.path(), &c.cfg);
    execute(&c, "fix").await;
    assert!(matches!(
        c.plan(true).as_slice(),
        [AdvanceTaskAction::RunPhase { mode: "test", .. }]
    ));
    c.request("run-testing", StatusCode::OK).await;
    execute(&c, "test").await;
    assert_eq!(c.task().state, "testing");
    assert_eq!(c.task().task_runtime.review_cycles, Some(2));
    assert!(matches!(
        c.plan(true).as_slice(),
        [AdvanceTaskAction::QueueMerge { .. }]
    ));
    assert_eq!(
        fs::read_to_string(c.dir.path().join(".macc/invocations")).unwrap(),
        "fix\ntest\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn only_a_successful_test_can_lead_to_review_or_merge() {
    for fail in [true, false] {
        let c = Case::new(1);
        runner(&c);
        c.request("run-review", StatusCode::CONFLICT).await;
        let before = c.task();
        c.request("run-testing", StatusCode::OK).await;
        assert_eq!(c.task().state, before.state);
        assert_eq!(c.task().current_phase(), "dev");
        for configured in [true, false] {
            assert!(matches!(
                c.plan(configured).as_slice(),
                [AdvanceTaskAction::RunPhase { mode: "test", .. }]
            ));
        }
        c.refused().await;
        if fail {
            fs::write(c.dir.path().join(".macc/fail"), "").unwrap();
        }
        execute(&c, "test").await;
        assert_eq!(c.task().task_runtime.review_cycles, None);
        if fail {
            assert_eq!(c.task().state, "blocked");
            assert_eq!(
                c.task().task_runtime.last_error_code.as_deref(),
                Some("E901")
            );
            assert!(c
                .task()
                .task_runtime
                .last_error
                .unwrap()
                .contains("failed-test"));
            c.refused().await;
            assert!(c.plan(true).is_empty() && c.plan(false).is_empty());
        } else {
            assert_eq!(c.task().state, "testing");
            c.request("run-review", StatusCode::OK).await;
            assert_eq!(c.task().state, "testing");
            assert_eq!(c.task().task_runtime.review_usage, None);
            c.refused().await;
            assert!(matches!(
                c.plan(false).as_slice(),
                [AdvanceTaskAction::RunPhase { mode: "review", .. }]
            ));
            execute(&c, "review").await;
            assert_eq!(c.task().state, "changes_requested");
            assert_eq!(c.task().task_runtime.review_cycles, Some(1));
            c.refused().await;
        }
    }
}

#[tokio::test]
async fn legacy_idle_destinations_cannot_supply_a_missing_result() {
    for (state, phase) in [("testing", "test"), ("reviewing", "review")] {
        let c = Case::new(1);
        c.set(|a| {
            a.state = state.into();
            a.task_runtime.current_phase = Some(phase.into());
            a.task_runtime.set_status(RuntimeStatus::Idle);
        });
        c.refused().await;
        assert!(c.plan(true).is_empty() && c.plan(false).is_empty());
        c.advance(&mut CoordinatorRunState::new()).await;
        assert_eq!(c.task().state, "blocked");
        assert_eq!(
            c.task().task_runtime.last_error_code.as_deref(),
            Some("E910")
        );
    }
}

#[tokio::test]
async fn manual_review_respects_busy_driver_and_disabled_automatic_phases() {
    let mut c = Case::new(1);
    c.cfg.phases = Default::default();
    Case::write_config(c.dir.path(), &c.cfg);
    let guard = macc_core::coordinator::control_plane::acquire_phase_driver(c.dir.path()).unwrap();
    c.refused().await;
    drop(guard);
    c.request("run-review", StatusCode::OK).await;
    assert_eq!(c.task().state, "in_progress");
    assert_eq!(c.task().current_phase(), "dev");
    assert!(matches!(
        c.plan(false).as_slice(),
        [AdvanceTaskAction::RunPhase { mode: "review", .. }]
    ));
}

#[path = "registry_retry_tests.rs"]
mod retry;

#[cfg(unix)]
#[tokio::test]
async fn restored_limit_and_web_actions_cannot_bypass_operator_review() {
    use macc_core::ops_motif::failure::{apply_failure_action, FailureAction};
    let mut c = Case::new(1);
    runner(&c);
    c.set(|a| {
        a.state = "blocked".into();
        let rt = &mut a.task_runtime;
        rt.set_status(RuntimeStatus::Failed);
        rt.current_phase = Some("fix".into());
        rt.review_cycles = Some(2);
        rt.set_last_error_details("E901", "review_budget", "limit reduced");
    });
    let paths = ProjectPaths::from_root(c.dir.path());
    assert!(apply_failure_action(&paths, "A", FailureAction::Salvage, |_| Ok(true)).unwrap());
    let held = c.task();
    let hold = held.task_runtime.manual_review_hold.as_ref().unwrap();
    c.cfg.max_review_cycles = Some(2);
    Case::write_config(c.dir.path(), &c.cfg);
    c.refused().await;
    for action in ["retry", "requeue", "abandon", "reassign"] {
        let (status, body) = post(
            c.app.clone(),
            &format!("A/{action}"),
            json!({"kind":action,"tool":"other"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{action}: {body}");
    }
    c.advance(&mut CoordinatorRunState::new()).await;
    assert_eq!(c.task(), held);
    assert!(!paths.root.join(".macc/invocations").exists());
    let release = FailureAction::Release {
        hold: &hold.id,
        evidence: "inspected the candidate",
    };
    assert!(apply_failure_action(&paths, "A", release, |_| Ok(true)).unwrap());
    execute(&c, "fix").await;
    assert_eq!(c.task().task_runtime.review_cycles, Some(2));
    assert_eq!(
        fs::read_to_string(paths.root.join(".macc/invocations")).unwrap(),
        "fix\n"
    );
}
