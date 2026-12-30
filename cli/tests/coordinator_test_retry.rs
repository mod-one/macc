//! A CLI retry records a requirement. Only a matching native test job can fulfil it.
#![cfg(unix)]
use macc_core::{
    config::{CanonicalConfig, CoordinatorConfig},
    coordinator::{
        control_plane::advance_tasks_native,
        engine::{build_advance_actions, AdvanceTaskAction},
        runtime::CoordinatorRunState,
        state::{coordinator_state_registry_load, coordinator_state_registry_save},
    },
    ProjectPaths,
};
use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command, time::Duration};

fn retry(root: &Path, phase: &str, accepted: bool) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_macc"))
        .current_dir(root)
        .args([
            "coordinator",
            "retry-phase",
            "--retry-task",
            "A",
            "--retry-phase",
            phase,
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.success(), accepted, "{output:?}");
    if accepted {
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("Test retry queued for A"),
            "{output:?}"
        );
    }
    String::from_utf8_lossy(&output.stderr).into_owned()
}

async fn execute(root: &Path, cfg: &CoordinatorConfig) {
    let mut driver = CoordinatorRunState::new();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            advance_tasks_native(
                root,
                &Default::default(),
                Some(cfg),
                None,
                1,
                &mut driver,
                None,
            )
            .await
            .unwrap();
            let registry = coordinator_state_registry_load(root, &Default::default()).unwrap();
            let task = &registry["tasks"][0];
            if task["state"] != "in_progress" {
                break;
            }
            assert_eq!(task["task_runtime"]["current_phase"], "test");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[test]
fn test_retry_cannot_requeue_a_different_phase_or_override_a_hold() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join(".macc")).unwrap();
    fs::write(root.join(".macc/macc.yaml"), "tools:\n  enabled: []\n").unwrap();
    let args = Default::default();
    for (phase, code, claim) in [
        ("fix", "E901", "owner"),
        ("test", "E903", "owner"),
        ("test", "E901", ""),
    ] {
        coordinator_state_registry_save(root, &args, &json!({"tasks":[{
            "id":"A","state":"blocked","worktree":{"branch":"candidate","worktree_path":"worker"},
            "task_runtime":{"claim_id":claim,"status":"failed","current_phase":phase,"last_error_code":code}
        }]})).unwrap();
        let before = coordinator_state_registry_load(root, &args).unwrap();
        retry(root, "test", false);
        assert_eq!(
            coordinator_state_registry_load(root, &args).unwrap(),
            before
        );
    }
}

#[tokio::test]
async fn explicit_retry_requires_a_new_success_on_the_retained_worker() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let worker = root.join("worker");
    for args in [
        vec!["init", "-qb", "main"],
        vec!["config", "user.name", "Fixture"],
        vec!["config", "user.email", "fixture@example.invalid"],
        vec!["commit", "--allow-empty", "-qm", "base"],
        vec!["worktree", "add", "-qb", "candidate", "worker"],
        vec![
            "-C",
            "worker",
            "commit",
            "--allow-empty",
            "-qm",
            "candidate",
        ],
    ] {
        assert!(Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    fs::create_dir_all(root.join(".macc/state")).unwrap();
    fs::create_dir_all(worker.join(".macc")).unwrap();
    fs::write(root.join(".macc/state/coordinator.ipc.addr"), "127.0.0.1:9").unwrap();
    let mut cfg = CoordinatorConfig::default();
    cfg.phases.testing.enabled = true;
    cfg.phases.review.enabled = true;
    cfg.max_review_cycles = Some(1);
    let mut config = CanonicalConfig::default();
    config.automation.coordinator = Some(cfg.clone());
    fs::write(
        ProjectPaths::from_root(root).config_path,
        config.to_yaml().unwrap(),
    )
    .unwrap();
    let runner = worker.join(".macc/test.sh");
    fs::write(
        &runner,
        r#"#!/bin/sh
set -eu
echo "$MACC_SESSION_PHASE" >> .macc/invocations
test "$MACC_SESSION_PHASE" = test
if test -f .macc/fail; then echo failed-test; exit 1; fi
"#,
    )
    .unwrap();
    fs::set_permissions(&runner, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        worker.join(".macc/tool.json"),
        json!({"id":"fixture","performer":{"runner":runner,"session":{"enabled":false}}})
            .to_string(),
    )
    .unwrap();
    let args = Default::default();
    coordinator_state_registry_save(
        root,
        &args,
        &json!({"tasks":[{
            "id":"A","state":"in_progress","tool":"fixture",
            "worktree":{"branch":"candidate","base_branch":"main","worktree_path":worker},
            "task_runtime":{"claim_id":"owner","status":"phase_done","current_phase":"dev"}
        }]}),
    )
    .unwrap();
    let load = || coordinator_state_registry_load(root, &args).unwrap();
    let task = || load()["tasks"][0].clone();
    fs::write(worker.join(".macc/fail"), "").unwrap();
    execute(root, &cfg).await;
    cfg.phases.testing.enabled = false;
    let plan = || {
        build_advance_actions(
            &load(),
            &Default::default(),
            "2026-12-30T00:00:00Z",
            cfg.max_review_cycles,
            &cfg.phases,
            true,
        )
        .unwrap()
    };
    let mut previous = json!(null);
    for success in [false, true] {
        let failed = task();
        assert_eq!(failed["state"], "blocked");
        assert_eq!(failed["task_runtime"]["last_error_code"], "E901");
        assert!(failed["task_runtime"]["last_error"]
            .as_str()
            .unwrap()
            .contains("failed-test"));
        assert!(plan().is_empty());
        retry(root, if success { "test" } else { "testing" }, true);
        let queued = task();
        assert_eq!(queued["state"], "in_progress");
        assert_eq!(queued["worktree"], failed["worktree"]);
        let rt = &queued["task_runtime"];
        assert_eq!(rt["claim_id"], "owner");
        assert_eq!(rt["last_error"], failed["task_runtime"]["last_error"]);
        assert!(rt["operator_test_required"].is_string());
        assert_ne!(rt["operator_test_required"], previous);
        previous = rt["operator_test_required"].clone();
        assert!(matches!(
            plan().as_slice(),
            [AdvanceTaskAction::RunPhase { mode: "test", .. }]
        ));
        retry(root, "test", false);
        retry(root, "review", false);
        assert_eq!(task(), queued);
        if success {
            fs::remove_file(worker.join(".macc/fail")).unwrap();
        }
        execute(root, &cfg).await;
    }
    let passed = task();
    assert_eq!(passed["state"], "testing");
    assert_eq!(passed["task_runtime"]["status"], "phase_done");
    assert!(passed["task_runtime"]["operator_test_required"].is_null());
    assert!(passed["task_runtime"]["last_error_code"].is_null());
    assert_eq!(
        fs::read_to_string(worker.join(".macc/invocations")).unwrap(),
        "test\ntest\ntest\n"
    );
    assert!(retry(root, "test", false).contains("macc coordinator run"));
    assert_eq!(task(), passed);
    assert!(matches!(
        plan().as_slice(),
        [AdvanceTaskAction::RunPhase { mode: "review", .. }]
    ));
}
