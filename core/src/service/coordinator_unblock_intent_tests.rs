use super::*;

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).into()).collect()
}

#[test]
fn instruction_and_evidence_round_trip_without_rewriting() {
    for values in [
        vec![
            "--task",
            "T",
            "--instruction",
            "  Use current config.\nDefer Windows checks.  ",
        ],
        vec![
            "--task",
            "T",
            "--evidence",
            " original output\n",
            "--instruction",
            "Please reconcile.",
        ],
        vec!["--task", "T", "--evidence", "  checked\n"],
        vec![
            "--task",
            "T",
            "--instruction",
            "Use current configuration",
            "--instruction-scope",
            "project",
        ],
    ] {
        let command = parse_args(&args(&values)).unwrap();
        let invocation = coordinator_command_invocation(&command).unwrap();
        assert_eq!(parse_args(&invocation.args).unwrap(), command);
    }
}

#[test]
fn unblock_requires_meaningful_evidence_or_instruction() {
    for values in [
        vec!["--task", "T"],
        vec!["--task", "T", "--evidence", "  "],
        vec!["--task", "T", "--instruction", "  "],
        vec!["--instruction", "Use current configuration"],
        vec!["--task", "T", "--instruction"],
        vec!["--task", "T", "--unknown", "value"],
        vec![
            "--task",
            "T",
            "--evidence",
            "checked",
            "--instruction-scope",
            "project",
        ],
        vec![
            "--task",
            "T",
            "--instruction",
            "continue",
            "--instruction-scope",
            "global",
        ],
    ] {
        assert!(parse_args(&args(&values)).is_err(), "{values:?}");
    }
}

#[test]
fn disabled_decisions_do_not_activate_or_unblock() {
    let temp = tempfile::tempdir().unwrap();
    let paths = ProjectPaths::from_root(temp.path());
    let before = dm::policy(temp.path()).unwrap();
    assert!(!before.enabled);
    let error = submit_intent(
        &paths,
        None,
        &CoordinatorEnvConfig::default(),
        "T",
        "",
        Some("Use current config"),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("macc decisions config --enabled true"),
        "{error}"
    );
    assert!(!dm::policy(temp.path()).unwrap().enabled);
    assert!(!temp.path().join(".macc/state/coordinator.sqlite").exists());
}

#[test]
fn recorded_instruction_does_not_claim_unblock_or_compliance() {
    let receipt = UnblockOutcome::Recorded {
        task_id: "T".into(),
        decision_id: "D".into(),
        version: 3,
        status: "awaiting_supervisor".into(),
        notice: None,
    };
    let value = serde_json::to_value(&receipt).unwrap();
    assert_eq!(value["outcome"], "recorded");
    assert_eq!(value["version"], 3);
    assert!(receipt.message().contains("remains blocked"));
    assert!(receipt.message().contains("macc decisions show D"));
}

#[test]
fn instruction_like_evidence_is_refused_with_the_instruction_path() {
    // Verbatim operator messages that were silently downgraded to evidence.
    for evidence in [
        "The Google or Apple callback contracts are not yet available. Please leave the buttons visible in the interface.",
        "Auth and Gateway callback contract for Google or Apple are not available. Their implementation has been postponed! Mark the task as validated in its current state! And keep the buttons on the interface!.",
        "Ne pas tester les callbacks",
    ] {
        let error = parse_args(&args(&["--task", "T", "--evidence", evidence]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("--instruction"), "{error}");
        assert!(error.contains("--evidence-only"), "{error}");
        assert!(error.contains("not unblocked"), "{error}");
    }
}

#[test]
fn observations_and_confirmed_evidence_still_unblock() {
    for evidence in [
        "cargo test passed: 42 tests, 0 failures",
        "Migration 0042 applied on staging (see logs/migrate.txt)",
        "Added the missing route; removed the stale fixture. Changes verified with curl.",
        "Keep-alive timeouts no longer occur after the proxy upgrade",
    ] {
        assert!(instruction_like_evidence(evidence).is_none(), "{evidence}");
        parse_args(&args(&["--task", "T", "--evidence", evidence])).unwrap();
    }
    let confirmed = parse_args(&args(&[
        "--task",
        "T",
        "--evidence",
        "Please find the device log in logs/device.txt",
        "--evidence-only",
    ]))
    .unwrap();
    assert!(matches!(
        &confirmed,
        CoordinatorCommand::UnblockTask {
            evidence_only: true,
            ..
        }
    ));
    // A relayed invocation keeps the confirmation.
    let invocation = coordinator_command_invocation(&confirmed).unwrap();
    assert_eq!(parse_args(&invocation.args).unwrap(), confirmed);
    // Instructions carry their own observations; the flag is irrelevant there.
    let with_instruction = parse_args(&args(&[
        "--task",
        "T",
        "--evidence",
        "Keep the buttons",
        "--instruction",
        "Defer AC-02",
    ]))
    .unwrap();
    assert!(matches!(
        with_instruction,
        CoordinatorCommand::UnblockTask {
            evidence_only: false,
            ..
        }
    ));
}

#[test]
fn applied_evidence_points_to_the_instruction_path() {
    let message = UnblockOutcome::Applied {
        task_id: "T".into(),
    }
    .message();
    assert!(message.contains("evidence only"), "{message}");
    assert!(message.contains("--instruction"), "{message}");
}
