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
    };
    let value = serde_json::to_value(&receipt).unwrap();
    assert_eq!(value["outcome"], "recorded");
    assert_eq!(value["version"], 3);
    assert!(receipt.message().contains("remains blocked"));
    assert!(receipt.message().contains("macc decisions show D"));
}
