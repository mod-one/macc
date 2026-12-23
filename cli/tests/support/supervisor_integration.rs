//! Baseline-aware validation, reference-branch publishing and retry regressions.
use super::*;

fn git_out(root: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_owned()
}
fn settled(root: &Path, status: &str) -> Value {
    let waited = std::panic::catch_unwind(|| {
        wait_for(|| report(root).is_some_and(|v| v["intervention"]["status"] == status));
    });
    if let Err(error) = waited {
        eprintln!(
            "Expected {status}; latest supervisor report: {:?}",
            report(root)
        );
        std::panic::resume_unwind(error);
    }
    report(root).unwrap()
}
fn edit_config(root: &Path, from: &str, to: &str) {
    let config = root.join(".macc/macc.yaml");
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains(from));
    std::fs::write(config, text.replace(from, to)).unwrap();
}

#[test]
fn validation_already_failing_on_the_base_does_not_block_the_repair() {
    let temp = fixture(false);
    let root = temp.path();
    let command = "echo 'TAP version 13'; echo '1..1'; echo 'not ok 1 - known failure'; exit 1";
    edit_config(
        root,
        "    validation_commands:\n",
        &format!("    validation_commands:\n      - \"{command}\"\n"),
    );
    let supervisor = start(root);
    let r = settled(root, "recovered");
    assert_eq!(r["intervention"]["preexisting_failures"], json!([command]));
    assert!(r["intervention"]["detail"]
        .as_str()
        .unwrap()
        .contains("already failing on the unmodified base"));
    let dir = Path::new(r["intervention"]["log_dir"].as_str().unwrap());
    assert!(dir.join("baseline-0.log").exists());
    assert!(!dir.join("baseline-1.log").exists());
    // The independent verifier is told to compare both logs.
    assert!(std::fs::read_to_string(dir.join("verification-prompt.txt"))
        .unwrap()
        .contains("baseline-N.log"));
    assert_eq!(
        std::fs::read_to_string(root.join("defect.txt")).unwrap(),
        "fixed\n"
    );
    assert!(r["intervention"]["next_action"].is_null());
    drop(supervisor);
}

#[test]
fn validation_blocks_a_second_failing_test_with_ai_disabled() {
    let command = "echo 'TAP version 13'; echo '1..2'; echo 'not ok 1 - old'; if grep -q fixed defect.txt; then echo 'not ok 2 - second'; else echo 'ok 2 - second'; fi; exit 1";
    assert_validation_retained(command, "introduced failing tests: second");
}

#[test]
fn validation_retains_opaque_failure_with_ai_disabled() {
    assert_validation_retained(
        "echo environment-broken; exit 1",
        "Validation indeterminate",
    );
}

fn assert_validation_retained(command: &str, expected: &str) {
    let temp = fixture(false);
    let root = temp.path();
    edit_config(root, "    validation_commands:\n", &format!("    max_repair_rounds: 1\n    ai_verification_enabled: false\n    validation_commands:\n      - \"{command}\"\n"));
    let _supervisor = start(root);
    let r = settled(root, "escalated");
    let intervention = &r["intervention"];
    assert!(
        intervention["detail"].as_str().unwrap().contains(expected),
        "{intervention}"
    );
    assert!(intervention["commit"].is_null());
    assert!(intervention["restart_pid"].is_null());
    let slot = Path::new(intervention["worktree"].as_str().unwrap());
    assert_eq!(std::fs::read(slot.join("defect.txt")).unwrap(), b"fixed\n");
    assert_eq!(std::fs::read(root.join("defect.txt")).unwrap(), b"broken\n");
    let logs = Path::new(intervention["log_dir"].as_str().unwrap());
    assert!(logs.join("validation-0.log").is_file());
    assert!(logs.join("baseline-0.log").is_file());
}

#[test]
fn repair_is_published_to_the_reference_branch_not_the_checked_out_branch() {
    let temp = fixture(false);
    let root = temp.path();
    git(root, &["checkout", "-q", "-b", "feature"]);
    let feature = git_out(root, &["rev-parse", "feature"]);
    let supervisor = start(root);
    let r = settled(root, "recovered");
    assert_eq!(r["intervention"]["target_branch"], "master");
    assert_eq!(git_out(root, &["show", "master:defect.txt"]), "fixed");
    assert_eq!(
        git_out(root, &["rev-parse", "master"]),
        r["intervention"]["commit"].as_str().unwrap()
    );
    // The operator's checkout is left exactly where it was.
    assert_eq!(git_out(root, &["rev-parse", "feature"]), feature);
    assert_eq!(git_out(root, &["branch", "--show-current"]), "feature");
    assert_eq!(
        std::fs::read_to_string(root.join("defect.txt")).unwrap(),
        "broken\n"
    );
    assert!(!Path::new(r["intervention"]["worktree"].as_str().unwrap()).exists());
    drop(supervisor);
}

#[test]
fn unrelated_local_changes_no_longer_block_and_overlapping_ones_are_preserved() {
    let temp = fixture(false);
    let root = temp.path();
    // The coordinator's own preflight decides whether a dirty reference
    // checkout may run; the supervisor must not be stricter than it.
    edit_config(
        root,
        "    reference_branch: master\n",
        "    reference_branch: master\n    require_clean_reference_branch: false\n",
    );
    std::fs::write(root.join("notes.txt"), "scratch\n").unwrap();
    std::fs::write(root.join("defect.txt"), "operator edit\n").unwrap();
    let supervisor = start(root);
    let r = settled(root, "integration_deferred");
    let candidate = r["intervention"]["commit"].as_str().unwrap();
    assert_eq!(
        git_out(root, &["show", &format!("{candidate}:defect.txt")]),
        "fixed"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("defect.txt")).unwrap(),
        "operator edit\n"
    );
    assert_eq!(git_out(root, &["show", "master:defect.txt"]), "broken");
    // Removing the overlap is new evidence: the same slot is integrated.
    git(root, &["checkout", "--", "defect.txt"]);
    let r = settled(root, "recovered");
    assert_eq!(r["intervention"]["commit"], candidate);
    let resumed = Path::new(r["intervention"]["log_dir"].as_str().unwrap());
    assert!(!resumed.join("repair-prompt.txt").exists());
    assert!(!resumed.join("verification-prompt.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("defect.txt")).unwrap(),
        "fixed\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("notes.txt")).unwrap(),
        "scratch\n"
    );
    assert!(r["intervention"]["restart_pid"].as_i64().is_some());
    drop(supervisor);
}

#[test]
fn explicit_retry_rediagnoses_in_a_slot_that_still_holds_the_repair() {
    let temp = fixture(true);
    let root = temp.path();
    let supervisor = start(root);
    let r = settled(root, "escalated");
    let slot = Path::new(r["intervention"]["worktree"].as_str().unwrap()).to_path_buf();
    assert!(!git_out(&slot, &["status", "--porcelain"]).is_empty());
    drop(supervisor);
    let script = root.join(".macc/fake-agent.sh");
    std::fs::write(
        &script,
        std::fs::read_to_string(&script).unwrap().replace(
            "\"candidate_verdict\":\"defective\"",
            "\"candidate_verdict\":\"verified\"",
        ),
    )
    .unwrap();
    let supervisor = Supervisor(
        Command::new(env!("CARGO_BIN_EXE_macc"))
            .args([
                "--cwd",
                root.to_str().unwrap(),
                "supervisor",
                "start",
                "--retry",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let r = settled(root, "recovered");
    assert_eq!(r["intervention"]["attempt"], 2);
    assert!(root
        .join(".macc/log/supervisor/run-fixture-1-attempt-2/diagnosis-prompt.txt")
        .exists());
    // The rejection kept in the slot is handed to the retried repair.
    assert!(std::fs::read_to_string(
        root.join(".macc/log/supervisor/run-fixture-1-attempt-2/repair-prompt.txt")
    )
    .unwrap()
    .contains("The previous state of this repair was rejected"));
    assert_eq!(
        std::fs::read_to_string(root.join("defect.txt")).unwrap(),
        "fixed\n"
    );
    drop(supervisor);
}

#[test]
fn missing_git_identity_escalates_before_any_ai_call() {
    let temp = fixture(false);
    let root = temp.path();
    git(root, &["config", "--unset", "user.name"]);
    git(root, &["config", "--unset", "user.email"]);
    let supervisor = Supervisor(
        Command::new(env!("CARGO_BIN_EXE_macc"))
            .args(["--cwd", root.to_str().unwrap(), "supervisor", "start"])
            .env("HOME", root.join(".macc/empty-home"))
            .env("XDG_CONFIG_HOME", root.join(".macc/empty-home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let r = settled(root, "escalated");
    assert!(r["intervention"]["detail"]
        .as_str()
        .unwrap()
        .contains("Git identity is missing"));
    assert!(r["intervention"]["next_action"]
        .as_str()
        .unwrap()
        .contains("macc doctor --fix"));
    let dir = Path::new(r["intervention"]["log_dir"].as_str().unwrap());
    assert!(!dir.join("diagnosis-prompt.txt").exists());
    drop(supervisor);
}

#[test]
fn report_command_prints_reason_next_step_and_macc_findings() {
    let temp = fixture(true);
    let root = temp.path();
    let supervisor = start(root);
    settled(root, "escalated");
    for command in ["report", "status"] {
        let output = Command::new(env!("CARGO_BIN_EXE_macc"))
            .args(["--cwd", root.to_str().unwrap(), "supervisor", command])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(output.status.success(), "{text}");
        assert!(
            text.contains("reason: Validation error: Repair verification rejected"),
            "{text}"
        );
        assert!(
            text.contains("next: The repair agent could not satisfy the independent verification in 3 round(s)"),
            "{text}"
        );
        assert!(text.contains("repair rounds: 3"), "{text}");
        assert!(text.contains("MACC findings (1):"), "{text}");
        assert!(
            text.contains("1. Normalized logs masked the precondition"),
            "{text}"
        );
    }
    drop(supervisor);
}

#[path = "supervisor_settings.rs"]
mod settings;

#[path = "supervisor_handoff.rs"]
mod handoff;

#[test]
fn autonomous_candidate_rechecks_advanced_reference_without_another_source_round() {
    let tmp = fixture(false);
    let root = tmp.path();
    edit_config(
        root,
        "    tool: fake\n",
        "    tool: fake\n    auto_restart: false\n",
    );
    std::fs::write(root.join("defect.txt"), "operator edit\n").unwrap();
    let first = start(root);
    let deferred = settled(root, "integration_deferred");
    drop(first);
    let old = deferred["intervention"]["commit"].as_str().unwrap();
    git(root, &["restore", "--", "defect.txt"]);
    std::fs::write(root.join("parallel.txt"), "separate delivery").unwrap();
    git(root, &["add", "parallel.txt"]);
    git(root, &["commit", "-qm", "advance reference"]);
    let second = start(root);
    let result = settled(root, "repair_integrated");
    assert_eq!(result["intervention"]["repair_rounds"], 0);
    assert_eq!(
        result["technical_recovery"]["reference"]["kind"],
        "application"
    );
    assert_ne!(result["intervention"]["commit"], old);
    assert_eq!(git_out(root, &["show", "HEAD:defect.txt"]), "fixed");
    assert_eq!(
        git_out(root, &["show", "HEAD:parallel.txt"]),
        "separate delivery"
    );
    let dir = Path::new(result["intervention"]["log_dir"].as_str().unwrap());
    assert!(dir.join("superseded-candidate.json").exists());
    assert!(dir.join("verification-round-0-prompt.txt").exists());
    assert!(!dir.join("repair-prompt.txt").exists());
    drop(second);
}
