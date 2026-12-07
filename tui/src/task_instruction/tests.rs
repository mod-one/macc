use super::*;
use crate::workspace_tests::{fixture, render, text};

fn panel() -> Panel {
    let target = Target {
        root: "/tmp/task-instruction-test".into(),
        plan_id: "plan-a".into(),
        graph_version: 1,
        task: "VERIFY".into(),
        reason: "Supported host unavailable".into(),
        route: None,
        alternative: None,
    };
    let mut panel = Panel {
        open: true,
        ..Default::default()
    };
    panel.drafts.insert(target.key(), Draft::default());
    panel.target = Some(target);
    panel
}

#[test]
fn scope_is_explicit_and_never_derived_from_instruction_text() {
    let mut panel = panel();
    panel.paste("For all projects, use current configuration");
    assert_eq!(panel.draft().unwrap().scope, dm::InstructionScope::Task);
    panel.field = 4;
    assert!(!panel.key(KeyCode::Char(' ')));
    assert_eq!(panel.draft().unwrap().scope, dm::InstructionScope::Project);
    assert_eq!(
        panel.draft().unwrap().instruction.text,
        "For all projects, use current configuration"
    );
    panel.key(KeyCode::Esc);
    assert_eq!(panel.draft().unwrap().scope, dm::InstructionScope::Project);
}

#[test]
fn exact_multiline_instruction_needs_no_proof_or_classification() {
    let mut panel = panel();
    let exact = "  Use the current config.\nDefer checks; report what is unverified.  ";
    assert!(!panel.can_send());
    for c in exact.chars() {
        assert!(!panel.key(KeyCode::Char(c)));
    }
    assert!(panel.can_send());
    assert_eq!(panel.draft().unwrap().instruction.text, exact);
    assert!(panel.draft().unwrap().evidence.text.is_empty());
    panel.key(KeyCode::Tab);
    for c in "Observed: 22H2\nNo 24H2 check run.".chars() {
        panel.key(KeyCode::Char(c));
    }
    panel.key(KeyCode::Tab);
    assert!(panel.key(KeyCode::Enter));
    assert_eq!(panel.draft().unwrap().instruction.text, exact);
    assert_eq!(
        panel.draft().unwrap().evidence.text,
        "Observed: 22H2\nNo 24H2 check run."
    );
    panel.key(KeyCode::Esc);
    assert!(!panel.open);
    assert_eq!(panel.draft().unwrap().instruction.text, exact);
}

#[test]
fn editor_handles_utf8_without_changing_other_text() {
    let mut e = Editor::default();
    for c in "AéB".chars() {
        e.key(KeyCode::Char(c));
    }
    e.key(KeyCode::Left);
    e.key(KeyCode::Backspace);
    assert_eq!(e.text, "AB");
    e.key(KeyCode::Char('é'));
    e.key(KeyCode::Delete);
    assert_eq!(e.text, "Aé");
    e.key(KeyCode::Home);
    e.key(KeyCode::Enter);
    assert_eq!(e.text, "\nAé");
}

#[test]
fn pasted_text_is_not_interpreted_as_navigation_or_submission() {
    let mut panel = panel();
    let exact = "\tUse existing configuration.\r\n?:rse\nKeep checks deferred.";
    panel.paste(exact);
    assert_eq!(panel.draft().unwrap().instruction.text, exact);
    assert_eq!(panel.field, 0);
    assert!(panel.pending.is_none());
    assert!(panel.open);
}

#[test]
fn modal_owns_text_and_visibly_separates_instruction_from_evidence() {
    let (_temp, mut state) = fixture();
    state.goto_screen(Screen::CoordinatorLive);
    state.task_instruction = panel();
    for c in "?:rsH".chars() {
        handle_key(&mut state, KeyCode::Char(c));
    }
    assert_eq!(
        state.task_instruction.draft().unwrap().instruction.text,
        "?:rsH"
    );
    assert!(!state.command_palette_open);
    assert!(!state.help_open);
    assert_eq!(state.current_screen(), Screen::CoordinatorLive);
    let view = text(&render(&state, 150, 48));
    assert!(view.contains("Instruction to supervisor"));
    assert!(view.contains("Evidence / observation (optional, not a passed check)"));
    assert!(view.contains("awaiting supervisor"));
    assert!(view.contains("Send instruction"));
    assert!(text(&render(&state, 80, 24)).contains("Instruction to supervisor"));
}

#[test]
fn receipt_prevents_duplicate_submission_and_errors_preserve_draft() {
    let mut panel = panel();
    panel.key(KeyCode::Char('x'));
    let key = panel.target.as_ref().unwrap().key();
    let (tx, rx) = mpsc::channel();
    panel.pending = Some(rx);
    assert!(!panel.can_send());
    tx.send((key.clone(), Err("Ownership changed".into())))
        .unwrap();
    panel.poll();
    assert_eq!(
        panel.draft().unwrap().error.as_deref(),
        Some("Ownership changed")
    );
    assert_eq!(panel.draft().unwrap().instruction.text, "x");
    assert!(panel.can_send());
    let (tx, rx) = mpsc::channel();
    panel.pending = Some(rx);
    tx.send((key, Ok("Recorded, awaiting supervisor".into())))
        .unwrap();
    panel.poll();
    assert!(!panel.can_send());
    assert!(!panel.editing());
}

fn native_fixture() -> (tempfile::TempDir, AppState) {
    let (temp, mut state) = fixture();
    let root = temp.path();
    for args in [
        vec!["init", "-qb", "main"],
        vec!["config", "user.name", "TUI operator"],
        vec!["config", "user.email", "tui@example.invalid"],
    ] {
        assert!(
            macc_core::git::run_git_output_mapped(root, &args, "initialize instruction test")
                .unwrap()
                .status
                .success()
        );
    }
    let graph = serde_json::json!({"tasks":[{"id":"BLOCKED", "title":"Implement feasible work"}]});
    std::fs::write(root.join("prd.json"), graph.to_string()).unwrap();
    let mut config = macc_core::config::CanonicalConfig::default();
    config.automation.coordinator = Some(macc_core::config::CoordinatorConfig {
        prd_file: Some("prd.json".into()),
        reference_branch: Some("main".into()),
        decisions: Some(dm::Policy {
            enabled: true,
            ..Default::default()
        }),
        ..Default::default()
    });
    std::fs::write(root.join(".macc/macc.yaml"), config.to_yaml().unwrap()).unwrap();
    let mut registry = macc_core::coordinator::model::TaskRegistry::from_value(&graph).unwrap();
    // Keep the registry timestamp durable rather than synthesized on every read.
    registry.updated_at = Some("2026-01-01T00:00:00Z".into());
    registry.tasks[0].state = "blocked".into();
    registry.tasks[0].task_runtime.last_error_message = Some("Supported host unavailable".into());
    macc_core::coordinator::state::coordinator_state_registry_save(
        root,
        &Default::default(),
        &registry.to_value().unwrap(),
    )
    .unwrap();
    dm::Store::open(root)
        .unwrap()
        .ensure_plan(root, std::path::Path::new("prd.json"), "main", &registry)
        .unwrap();
    state.client_context.project_root = root.into();
    state.working_copy = Some(config.clone());
    state.config = Some(config);
    state.goto_screen(Screen::CoordinatorLive);
    state.refresh_coordinator_snapshot();
    (temp, state)
}

fn finish_recording(state: &mut AppState) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while state.task_instruction.pending.is_some() && std::time::Instant::now() < deadline {
        state.task_instruction.poll();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        state.task_instruction.pending.is_none(),
        "instruction recording did not finish"
    );
}

#[test]
fn blocked_live_action_records_versioned_instruction_without_unblocking() {
    let (temp, mut state) = native_fixture();
    assert_eq!(state.coordinator_snapshot.as_ref().unwrap().active, 0);
    assert_eq!(state.selected_live_task().unwrap().task_id, "BLOCKED");
    let command = command_catalog::resolve(&state, KeyCode::Char('e'), false).unwrap();
    assert_eq!(command.action, command_catalog::Action::RequestTaskChange);
    assert!(command.enabled);
    handle_key(&mut state, KeyCode::Char('e'));
    assert!(state.task_instruction.open);
    let instruction = "  Use this configuration.\nDefer checks; keep obligations and report.  ";
    for c in instruction.chars() {
        handle_key(&mut state, KeyCode::Char(c));
    }
    handle_key(&mut state, KeyCode::Tab);
    let evidence = "  host reports 22H2\n24H2 was not tested.  ";
    for c in evidence.chars() {
        handle_key(&mut state, KeyCode::Char(c));
    }
    handle_shortcut(&mut state, KeyCode::Char('s'), true);
    finish_recording(&mut state);
    let draft = state.task_instruction.draft().unwrap();
    assert!(draft.error.is_none(), "{:?}", draft.error);
    assert!(draft
        .receipt
        .as_ref()
        .unwrap()
        .contains("awaiting_supervisor"));
    let snapshot = dm::snapshot(temp.path()).unwrap();
    let decision = snapshot["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["resolution"]["text"] == instruction)
        .unwrap();
    assert_eq!(decision["resolution"]["response_mode"], "custom");
    assert!(decision["resolution"]["fields"].get("performed").is_none());
    assert!(decision["request"]["context"]
        .as_str()
        .unwrap()
        .ends_with(evidence));
    assert_eq!(dm::registry(temp.path()).unwrap().tasks[0].state, "blocked");
}

#[test]
fn instruction_submission_rejects_source_drift_and_keeps_draft() {
    let (temp, mut state) = native_fixture();
    handle_key(&mut state, KeyCode::Char('e'));
    for c in "Keep the original contract".chars() {
        handle_key(&mut state, KeyCode::Char(c));
    }
    std::fs::write(
        temp.path().join("prd.json"),
        r#"{"tasks":[{"id":"BLOCKED","title":"Changed outside MACC"}]}"#,
    )
    .unwrap();
    handle_shortcut(&mut state, KeyCode::Char('s'), true);
    finish_recording(&mut state);
    let draft = state.task_instruction.draft().unwrap();
    let error = draft
        .error
        .as_deref()
        .expect("source drift must be rejected");
    assert!(
        error.contains("PRD edits awaiting approval") || error.contains("source drift"),
        "{error}"
    );
    assert!(draft.receipt.is_none());
    assert_eq!(draft.instruction.text, "Keep the original contract");
    assert_eq!(dm::registry(temp.path()).unwrap().tasks[0].state, "blocked");
}

#[test]
fn instruction_rejects_a_task_id_shared_with_a_retained_plan() {
    let (temp, mut state) = native_fixture();
    let graph =
        serde_json::json!({"tasks":[{"id":"BLOCKED","title":"Different retained contract"}]});
    std::fs::write(temp.path().join("retained.json"), graph.to_string()).unwrap();
    let retained = macc_core::coordinator::model::TaskRegistry::from_value(&graph).unwrap();
    dm::Store::open(temp.path())
        .unwrap()
        .ensure_plan(
            temp.path(),
            std::path::Path::new("retained.json"),
            "main",
            &retained,
        )
        .unwrap();
    let original = dm::registry(temp.path()).unwrap();
    handle_key(&mut state, KeyCode::Char('e'));
    state
        .task_instruction
        .paste("Do not retarget this instruction");
    handle_shortcut(&mut state, KeyCode::Char('s'), true);
    finish_recording(&mut state);
    let draft = state.task_instruction.draft().unwrap();
    assert!(draft
        .error
        .as_deref()
        .unwrap()
        .contains("also exists in another PRD"));
    assert!(draft.receipt.is_none());
    assert_eq!(dm::registry(temp.path()).unwrap(), original);
    assert_eq!(draft.instruction.text, "Do not retarget this instruction");
}

#[test]
fn routed_form_explains_owner_and_limits_and_can_switch_recipient() {
    let (_temp, mut state) = fixture();
    state.goto_screen(Screen::CoordinatorLive);
    let mut panel = panel();
    let target = panel.target.as_mut().unwrap();
    // `e` on VERIFY, which waits on a decision owned by AUTH-001: the form
    // opened on the owner, with VERIFY kept as the alternative.
    target.task = "AUTH-001".into();
    target.reason = "Repair conflicts".into();
    target.route = Some(dm::InstructionRoute {
        owner_task: "AUTH-001".into(),
        decision_id: "76adfe32-0000".into(),
        question: "AC-02 scope".into(),
        owner_blocked: true,
    });
    target.alternative = Some(("VERIFY".into(), "Supported host unavailable".into()));
    let key = target.key();
    panel.drafts.insert(key, Draft::default());
    state.task_instruction = panel;

    let view = text(&render(&state, 200, 60));
    assert!(view.contains("cannot declare a check passed"), "{view}");
    assert!(view.contains("belongs to AUTH-001"), "{view}");
    assert!(
        view.contains("[Send to: AUTH-001 · switch to VERIFY]"),
        "{view}"
    );

    for _ in 0..5 {
        handle_key(&mut state, KeyCode::Tab);
    }
    handle_key(&mut state, KeyCode::Enter);
    let target = state.task_instruction.target.as_ref().unwrap();
    assert_eq!(target.task, "VERIFY");
    assert_eq!(target.reason, "Supported host unavailable");
    let view = text(&render(&state, 200, 60));
    assert!(view.contains("Sending to VERIFY as selected"), "{view}");

    handle_key(&mut state, KeyCode::Enter);
    assert_eq!(
        state.task_instruction.target.as_ref().unwrap().task,
        "AUTH-001"
    );
}
