//! End-to-end operator interfaces against temporary native stores, without AI calls.
use macc_core::{
    config::CanonicalConfig,
    coordinator::{decisions as dm, model::TaskRegistry, state},
};
use serde_json::{json, Value};
use std::{
    path::Path,
    process::{Command, Output},
};

fn fixture() -> (tempfile::TempDir, dm::Decision) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec!["config", "user.name", "Test operator"],
        vec!["config", "user.email", "test@example.invalid"],
    ] {
        assert!(Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    std::fs::create_dir(root.join(".macc")).unwrap();
    let graph = json!({"tasks":[{"id":"T", "title":"Implement using available environment"}]});
    std::fs::write(root.join("prd.json"), graph.to_string()).unwrap();
    std::fs::write(root.join(".gitignore"), ".macc/\nfields.json\n").unwrap();
    for args in [vec!["add", "."], vec!["commit", "-qm", "fixture"]] {
        assert!(Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    let mut config = CanonicalConfig::default();
    let cfg = config
        .automation
        .coordinator
        .get_or_insert_with(Default::default);
    cfg.reference_branch = Some("main".into());
    cfg.prd_file = Some("prd.json".into());
    let policy = dm::Policy {
        enabled: true,
        ..Default::default()
    };
    cfg.decisions = Some(policy.clone());
    std::fs::write(root.join(".macc/macc.yaml"), config.to_yaml().unwrap()).unwrap();
    let mut registry = TaskRegistry::from_value(&graph).unwrap();
    registry.tasks[0].state = "blocked".into();
    registry.tasks[0].task_runtime.last_error = Some("Supported environment unavailable".into());
    registry.tasks[0].task_runtime.last_error_code = Some("E903".into());
    state::coordinator_state_registry_save(
        root,
        &Default::default(),
        &registry.to_value().unwrap(),
    )
    .unwrap();
    let mut store = dm::Store::open(root).unwrap();
    let plan = store
        .ensure_plan(root, Path::new("prd.json"), "main", &registry)
        .unwrap();
    let request = serde_json::from_value(json!({
        "idempotency_key":"environment", "task_id":"T", "kind":"intervention",
        "question":"Provide the supported environment?", "investigated":["Current environment lacks required version"],
        "recommendation":"Provide the environment", "impact":{"evidence":["Version check failed"]},
        "intervention":{"action":"Provide the supported environment", "inaccessible_reason":"The worker cannot provision it", "expected_result":"Report version and availability"}
    })).unwrap();
    let decision = store
        .submit(&plan, request, "agent:T", "agent", &policy)
        .unwrap();
    (temp, decision)
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_macc"))
        .arg("--cwd")
        .arg(root)
        .args(args)
        .env("MACC_INTERNAL_INVOCATION", "1")
        .env_remove("MACC_DECISION_ROOT")
        .env_remove("MACC_DECISION_ATTEMPT")
        .output()
        .unwrap()
}

fn json_result(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn cli_text_is_recorded_exactly_as_custom_and_waits_for_supervisor() {
    let (temp, decision) = fixture();
    let text = "  Use current configuration.\nDefer unavailable checks and report what remains.  ";
    let result = json_result(run(
        temp.path(),
        &[
            "decisions",
            "answer",
            &decision.id,
            "--version",
            &decision.version.to_string(),
            "--text",
            text,
        ],
    ));
    assert_eq!(result["status"], "awaiting_supervisor");
    assert_eq!(result["resolution"]["text"], text);
    assert_eq!(result["resolution"]["response_mode"], "custom");
    assert!(result["resolution"]["fields"].get("performed").is_none());
    assert!(result["message"]
        .as_str()
        .unwrap()
        .contains("no task has been unblocked"));
    let saved = state::coordinator_state_registry_load(temp.path(), &Default::default()).unwrap();
    assert_eq!(saved["tasks"][0]["state"], "blocked");
}

#[test]
fn explicit_fields_are_structured_but_custom_cannot_silently_acquire_them() {
    let (temp, decision) = fixture();
    let file = temp.path().join("fields.json");
    std::fs::write(&file, r#"{"performed":"yes","result":"Version was upgraded","intervention_response":"completed"}"#).unwrap();
    let base = [
        "decisions",
        "answer",
        &decision.id,
        "--version",
        &decision.version.to_string(),
        "--text",
        "Environment provisioned",
        "--fields-file",
        file.to_str().unwrap(),
    ];
    let rejected = run(
        temp.path(),
        &[base.as_slice(), &["--response-mode", "custom"]].concat(),
    );
    assert!(!rejected.status.success());
    let result = json_result(run(temp.path(), &base));
    assert_eq!(result["resolution"]["response_mode"], "structured");
    assert_eq!(result["resolution"]["fields"]["performed"], "yes");
}

#[test]
fn instruction_unblock_records_decision_and_preserves_task_blocker() {
    let (temp, _) = fixture();
    let before = state::coordinator_state_registry_load(temp.path(), &Default::default()).unwrap();
    let instruction = "Use current configuration; create a deferred verification task.";
    let output = run(
        temp.path(),
        &[
            "coordinator",
            "unblock-task",
            "--task",
            "T",
            "--instruction",
            instruction,
            "--evidence",
            "Current version: 22H2",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let message = String::from_utf8_lossy(&output.stdout);
    assert!(message.contains("Instruction recorded"), "{message}");
    assert!(message.contains("remains blocked"), "{message}");
    let after = state::coordinator_state_registry_load(temp.path(), &Default::default()).unwrap();
    assert_eq!(after["tasks"][0]["state"], "blocked");
    assert_eq!(
        after["tasks"][0]["task_runtime"]["last_error"],
        before["tasks"][0]["task_runtime"]["last_error"]
    );
    let store = dm::Store::open(temp.path()).unwrap();
    let decisions = store.decisions(&store.plans().unwrap()[0].id).unwrap();
    let recorded = decisions
        .iter()
        .find(|d| d.resolution.as_ref().is_some_and(|r| r.text == instruction))
        .unwrap();
    assert_eq!(recorded.status, "awaiting_supervisor");
}
