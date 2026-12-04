use super::{interaction::Control, *};

fn focus(center: &mut Center, control: Control) {
    for _ in 0..center.controls().len() {
        if center.controls()[center.focus] == control {
            return;
        }
        assert!(center.key_event(KeyCode::Tab).is_none());
    }
    panic!("control is not reachable with Tab");
}
fn suggested(center: &mut Center) {
    center.quick_menu = true;
    center.menu_index = 16;
    center.key_event(KeyCode::Enter);
    center.advanced_fields = false;
    center.focus = 0;
}
fn intervention() -> Center {
    let mut c = super::tests::center("high");
    let d = c.current.as_mut().unwrap();
    d.request.kind = "intervention".into();
    d.request.question = "Reconnect the device to finish verification".into();
    d.request.options.clear();
    d.request.intervention = Some(serde_json::from_value(json!({"action":"Reconnect the USB device","inaccessible_reason":"No physical access","expected_result":"Report the forwarded port and actual ADB state","verification":"The performer will check independently"})).unwrap());
    d.request.response_fields = vec![dm::ResponseField {
        id: "port_output".into(),
        label: "Forward port and ADB output".into(),
        required: true,
        multiline: true,
        choices: vec![],
    }];
    c.snapshot.as_mut().unwrap()["decisions"] = json!([d.clone()]);
    c
}

#[test]
fn project_scope_requires_explicit_selection_and_is_carried_by_custom_answer() {
    let mut c = intervention();
    let key = Center::key(c.current.as_ref().unwrap());
    c.drafts.entry(key.clone()).or_default().text =
        "All PRDs should use existing environments".into();
    assert_eq!(c.drafts[&key].instruction_scope, dm::InstructionScope::Task);
    focus(&mut c, Control::Scope);
    assert!(c.key_event(KeyCode::Right).is_none());
    let Some(Action::Answer {
        instruction_scope,
        text,
        ..
    }) = c.attempt_send(false)
    else {
        panic!("expected neutral answer");
    };
    assert_eq!(instruction_scope, dm::InstructionScope::Project);
    assert_eq!(text, "All PRDs should use existing environments");
}
#[test]
fn replacing_neutral_response_is_manual_versioned_and_keeps_original_text() {
    for status in ["awaiting_supervisor", "blocked_external"] {
        let mut c = intervention();
        let mut d = c.current.clone().unwrap();
        d.version = 2;
        d.status = status.into();
        d.resolution = Some(serde_json::from_value(json!({"response_mode":"custom","effects":"no_graph_change","answered_version":1,"text":"Original exact instruction\nKeep checks pending","selected_option_id":null,"actor":"Human","origin":"human_local_trust","policy_digest":"p","recorded_at":"now","advisory":false})).unwrap());
        c.snapshot.as_mut().unwrap()["decisions"] = json!([d.clone()]);
        c.open = false;
        c.manual = false;
        c.tick(None, false);
        assert!(!c.open);
        c.show_exact(d.clone());
        assert!(!c.controls().contains(&Control::Send));
        focus(&mut c, Control::Replace);
        assert!(c.key_event(KeyCode::Enter).is_none());
        assert_eq!(
            c.drafts.get(&Center::key(&d)).unwrap().text,
            d.resolution.as_ref().unwrap().text
        );
        c.drafts.get_mut(&Center::key(&d)).unwrap().text = "Revised instruction".into();
        c.key_event(KeyCode::Esc);
        c.show_exact(d.clone());
        focus(&mut c, Control::Replace);
        c.key_event(KeyCode::Enter);
        focus(&mut c, Control::Send);
        let Some(Action::Answer {
            version,
            text,
            response_mode,
            apply_patch,
            effects,
            ..
        }) = c.key_event(KeyCode::Enter)
        else {
            panic!("expected explicit versioned response")
        };
        assert_eq!(version, 2);
        assert_eq!(text, "Revised instruction");
        assert_eq!(response_mode, dm::AnswerMode::Custom);
        assert_eq!(effects, dm::AnswerEffects::NoGraphChange);
        assert!(!apply_patch);
        assert_eq!(c.current.as_ref().unwrap().resolution, d.resolution);
    }
}
#[test]
fn action_result_is_a_visible_form_and_missing_schema_field_gets_focus_before_send() {
    let mut c = intervention();
    c.snapshot.as_mut().unwrap()["policy"]["human_question_min_risk"] = "never_ask".into();
    let mut external = c.current.clone().unwrap();
    external.status = "blocked_external".into();
    c.snapshot.as_mut().unwrap()["decisions"] = json!([external]);
    c.show_exact(external);
    c.set_response_mode(dm::InterventionResponse::Completed);
    c.focus = 0;
    let fields = c.form_fields();
    let performed = fields.iter().position(|f| f.id == "performed").unwrap();
    assert!(c.controls()[c.focus] == Control::Field(performed));
    c.key_event(KeyCode::Char(' ')); // explicit confirmation, never preselected
    c.key_event(KeyCode::Tab); // actual result
    for ch in "reconnected !".chars() {
        assert!(c.key_event(KeyCode::Char(ch)).is_none());
    }
    focus(&mut c, Control::Send);
    assert!(c.key_event(KeyCode::Enter).is_none());
    assert!(c.message.contains("Forward port and ADB output"));
    assert!(c.controls()[c.focus] == Control::Field(0));
    assert_eq!(c.drafts["q@1"].fields["result"], "reconnected !");
    for ch in "5037; adb get-state: device".chars() {
        c.key_event(KeyCode::Char(ch));
    }
    focus(&mut c, Control::Send);
    let Some(Action::Answer {
        text,
        fields,
        outcome,
        ..
    }) = c.key_event(KeyCode::Enter)
    else {
        panic!("expected explicit send")
    };
    assert_eq!(fields["performed"], "yes");
    assert_eq!(fields["port_output"], "5037; adb get-state: device");
    assert_eq!(text, "reconnected !");
    assert_eq!(outcome, dm::AnswerOutcome::Answer);
}
#[test]
fn declining_an_intervention_never_claims_it_was_performed() {
    let mut c = intervention();
    focus(&mut c, Control::More);
    c.key_event(KeyCode::Enter);
    c.key_event(KeyCode::Down);
    c.key_event(KeyCode::Down); // cannot do this
    c.key_event(KeyCode::Enter);
    for ch in "I have no USB access either".chars() {
        c.key_event(KeyCode::Char(ch));
    }
    focus(&mut c, Control::Send);
    let Some(Action::Answer {
        fields, outcome, ..
    }) = c.key_event(KeyCode::Enter)
    else {
        panic!("expected honest rejection")
    };
    assert_eq!(outcome, dm::AnswerOutcome::Reject);
    assert!(!fields.contains_key("performed"));
    assert!(!fields.contains_key("result"));
}
#[test]
fn actual_app_routes_modal_keys_and_keeps_one_shared_command_footer() {
    let (_temp, mut state) = crate::workspace_tests::fixture();
    state.decision_center = intervention();
    state
        .decision_center
        .set_response_mode(dm::InterventionResponse::Completed);
    for (width, height) in [(40, 12), (80, 24), (110, 36)] {
        let rendered =
            crate::workspace_tests::text(&crate::workspace_tests::render(&state, width, height));
        assert!(rendered.contains("Esc"), "{rendered}");
        assert!(
            rendered.contains("1 yes") && rendered.contains("2 no"),
            "choice values must stay visible on small terminals: {rendered}"
        );
        assert!(rendered.contains("[Ctrl+P] Commands"));
        assert_eq!(rendered.matches("Commands ·").count(), 1);
        crate::workspace_tests::export_buffer("intervention-form", &state, width, height);
    }
    crate::handle_key(&mut state, KeyCode::Tab);
    for ch in "Typed result éà".chars() {
        crate::handle_key(&mut state, KeyCode::Char(ch));
    }
    crate::handle_key(&mut state, KeyCode::Enter);
    assert_eq!(
        state.decision_center.drafts["q@1"].fields["result"],
        "Typed result éà\n"
    );
    assert!(!state.command_palette_open);
    assert!(!state.help_open);
    crate::handle_key(&mut state, KeyCode::Esc);
    assert!(!state.decision_center.open);
}
#[test]
fn advanced_operator_forms_have_a_tab_and_enter_submission_path() {
    let mut c = super::tests::center("high");
    focus(&mut c, Control::More);
    c.key_event(KeyCode::Enter);
    for _ in 0..5 {
        c.key_event(KeyCode::Down);
    }
    c.key_event(KeyCode::Enter); // lifecycle menu
    c.key_event(KeyCode::Down); // withdraw
    c.key_event(KeyCode::Enter);
    for ch in "Obsolete request".chars() {
        c.key_event(KeyCode::Char(ch));
    }
    c.key_event(KeyCode::Tab); // Send
    let Some(Action::Operator {
        intent: dm::OperatorIntent::Withdraw { reason, .. },
        ..
    }) = c.key_event(KeyCode::Enter)
    else {
        panic!("ordinary keys must submit the reviewed action")
    };
    assert_eq!(reason, "Obsolete request");
}

#[test]
fn arrow_editing_respects_unicode_boundaries_and_field_cursors() {
    let mut c = super::tests::center("high");
    for ch in "éà".chars() {
        c.key_event(KeyCode::Char(ch));
    }
    c.key_event(KeyCode::Left);
    c.key_event(KeyCode::Char('X'));
    assert_eq!(c.drafts["q@1"].text, "éXà");
    c.key_event(KeyCode::Backspace);
    c.key_event(KeyCode::Delete);
    assert_eq!(c.drafts["q@1"].text, "é");
    c.key_event(KeyCode::Enter);
    c.key_event(KeyCode::Char('à'));
    c.key_event(KeyCode::Left);
    focus(&mut c, Control::Send);
    focus(&mut c, Control::Note);
    c.key_event(KeyCode::Char('Z'));
    assert_eq!(c.drafts["q@1"].text, "é\nZà");
}

#[test]
fn background_poll_does_not_consume_send_but_a_pending_mutation_blocks_double_submit() {
    let mut c = super::tests::center("high");
    c.key_event(KeyCode::Char('A'));
    let (_tx, rx) = mpsc::channel();
    c.rx = Some(rx);
    focus(&mut c, Control::Send);
    assert!(matches!(
        c.key_event(KeyCode::Enter),
        Some(Action::Answer { .. })
    ));
    c.submitting = true;
    assert!(c.key_event(KeyCode::Enter).is_none());
}

#[test]
fn independent_challenge_is_reachable_without_a_signature_and_cannot_send_an_answer() {
    let mut c = super::tests::center("high");
    c.snapshot.as_mut().unwrap()["policy"]["trust_mode"] = json!("secure_approval");
    for ch in "Exact response for approval".chars() {
        c.key_event(KeyCode::Char(ch));
    }
    focus(&mut c, Control::More);
    c.key_event(KeyCode::Enter);
    for _ in 0..12 {
        c.key_event(KeyCode::Down);
    }
    let Some(Action::Challenge { input, .. }) = c.key_event(KeyCode::Enter) else {
        panic!("prepare the exact challenge without requiring its future signature")
    };
    assert_eq!(input.text, "Exact response for approval");
    assert!(input.attestation.is_none());
}

#[test]
fn task_plan_patch_is_scrollable_and_requires_a_separate_explicit_acceptance() {
    let mut c = super::tests::center("high");
    let operations=(0..30).map(|i|json!({"op":"add_task","task":{"id":format!("NEW-{i}"),"title":format!("Followup {i}")}})).collect::<Vec<_>>();
    c.current.as_mut().unwrap().request.options[0].proposed_patch=Some(serde_json::from_value(json!({"plan_id":"p","base_graph_version":1,"idempotency_key":"review","reason":"Review all effects","operations":operations})).unwrap());
    suggested(&mut c);
    c.key_event(KeyCode::Right); // choose Keep, never an implicit acceptance
    focus(&mut c, Control::More);
    c.key_event(KeyCode::Enter);
    for _ in 0..10 {
        c.key_event(KeyCode::Down);
    }
    c.key_event(KeyCode::Enter);
    assert!(c.reviewing_patch);
    assert!(!c.drafts["q@1"].apply_patch);
    for _ in 0..5 {
        c.key_event(KeyCode::PageDown);
    }
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    terminal.draw(|f| c.draw(f)).unwrap();
    let screen = crate::workspace_tests::text(terminal.backend().buffer());
    assert!(
        screen.contains("NEW-29"),
        "the full patch must be scrollable: {screen}"
    );
    c.key_event(KeyCode::Enter); // Back is selected initially
    assert!(!c.reviewing_patch);
    assert!(!c.drafts["q@1"].apply_patch);
    focus(&mut c, Control::More);
    c.key_event(KeyCode::Enter);
    for _ in 0..10 {
        c.key_event(KeyCode::Down);
    }
    c.key_event(KeyCode::Enter);
    c.key_event(KeyCode::Tab);
    c.key_event(KeyCode::Enter);
    assert!(c.drafts["q@1"].apply_patch);
    focus(&mut c, Control::Send);
    assert!(matches!(
        c.key_event(KeyCode::Enter),
        Some(Action::Answer {
            apply_patch: true,
            ..
        })
    ));
}

#[test]
fn numbered_choice_goes_straight_to_send_without_an_extra_note() {
    let mut c = super::tests::center("high");
    suggested(&mut c);
    c.key_event(KeyCode::Char('1'));
    assert!(c.controls()[c.focus] == Control::Send);
    let Some(Action::Answer { text, option, .. }) = c.key_event(KeyCode::Enter) else {
        panic!("choose then Send")
    };
    assert_eq!(text, "Keep");
    assert_eq!(option.as_deref(), Some("keep"));
}
#[test]
fn a_single_typed_yes_no_field_is_the_answer_not_a_second_free_text_question() {
    let mut c = super::tests::center("high");
    c.current.as_mut().unwrap().request.options.clear();
    c.current.as_mut().unwrap().request.response_fields = vec![dm::ResponseField {
        id: "ready".into(),
        label: "Is access restored?".into(),
        required: true,
        multiline: false,
        choices: vec!["yes".into(), "no".into()],
    }];
    suggested(&mut c);
    c.key_event(KeyCode::Char('1'));
    assert!(c.controls()[c.focus] == Control::Send);
    let Some(Action::Answer { text, fields, .. }) = c.key_event(KeyCode::Enter) else {
        panic!("yes is enough for a declared binary question")
    };
    assert_eq!(text, "yes");
    assert_eq!(fields["ready"], "yes");
}
#[test]
fn recorded_answer_closes_the_popup_but_failure_and_pending_approval_do_not() {
    for outcome in ["resolved", "pending_human", "error", "approval_waiting"] {
        let mut c = super::tests::center("high");
        let mut fresh = c.current.clone().unwrap();
        if matches!(outcome, "resolved" | "approval_waiting") {
            fresh.status = "resolved".into();
            fresh.version = 2;
            fresh.resolution=Some(serde_json::from_value(json!({"answered_version":1,"text":"yes","selected_option_id":null,"actor":"operator","origin":"human_local_trust","policy_digest":"p","recorded_at":"2026-11-07T10:00:00Z"})).unwrap());
        }
        let (tx, rx) = mpsc::channel();
        c.rx = Some(rx);
        c.last = Some(Instant::now());
        c.submitting = true;
        c.answer_in_flight = Some(("q".into(), 1));
        tx.send(if outcome == "error" {
            Err("validation failed".into())
        } else {
            Ok(json!({"policy":c.policy(),"decisions":[fresh],"selected_decision_id":if outcome=="resolved" {Some("q")} else {None}}))
        })
        .unwrap();
        c.tick(None, false);
        assert_eq!(c.open, outcome != "resolved", "{outcome}");
        if outcome == "resolved" {
            c.tick(None, false);
            assert!(!c.open);
        }
    }
}
#[test]
fn recorded_history_does_not_show_pending_form_instructions_or_duplicate_action() {
    let mut c = intervention();
    let d = c.current.as_mut().unwrap();
    d.status = "resolved".into();
    d.resolution=Some(serde_json::from_value(json!({"text":"yes","selected_option_id":null,"actor":"operator","origin":"human_local_trust","policy_digest":"p","recorded_at":"2026-11-07T10:00:00Z"})).unwrap());
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    terminal.draw(|f| c.draw(f)).unwrap();
    let screen = crate::workspace_tests::text(terminal.backend().buffer());
    assert!(!screen.contains("Action needed"));
    assert!(!screen.contains("Required details"));
    assert!(!screen.contains("Choose an option"));
    assert!(!screen.contains("Confirm the action"));
    assert!(screen.contains("Close"));
}

#[test]
fn intervention_choices_precede_evidence_and_typed_deferral_needs_no_fake_result() {
    let mut c = intervention();
    c.current.as_mut().unwrap().request.options=serde_json::from_value(json!([
        {"id":"provide","label":"Provide device access","intervention_response":"completed"},
        {"id":"defer","label":"Keep observations unverified","intervention_response":"defer_observation"}
    ])).unwrap();
    c.snapshot.as_mut().unwrap()["decisions"] = json!([c.current.clone().unwrap()]);
    suggested(&mut c);
    c.focus = 0;
    assert!(c.controls()[0] == Control::Option);
    c.key_event(KeyCode::Char('2'));
    assert!(c.controls()[c.focus] == Control::Send);
    assert_eq!(
        c.response_mode(),
        dm::InterventionResponse::DeferObservation
    );
    assert!(!c.controls().iter().any(|c| matches!(c, Control::Field(_))));
    focus(&mut c, Control::Send);
    let Some(Action::Answer {
        option,
        fields,
        text,
        ..
    }) = c.key_event(KeyCode::Enter)
    else {
        panic!("deferral must send without an invented action");
    };
    assert_eq!(option.as_deref(), Some("defer"));
    assert!(!text.is_empty());
    assert!(!fields.contains_key("performed"));
    assert!(!fields.contains_key("result"));
}
#[test]
fn explicit_mode_does_not_silently_relabel_a_legacy_provide_choice() {
    let mut c = intervention();
    c.current.as_mut().unwrap().request.options =
        serde_json::from_value(json!([{"id":"provide","label":"Provide isolated access"}]))
            .unwrap();
    suggested(&mut c);
    c.focus = 0;
    c.key_event(KeyCode::Char('1'));
    assert!(c.controls()[c.focus] == Control::Mode);
    c.key_event(KeyCode::Char('3'));
    assert_eq!(c.drafts["q@1"].option, 0);
    assert_eq!(
        c.drafts["q@1"].fields[dm::RESPONSE_MODE],
        "defer_observation"
    );
    assert!(!c.controls().iter().any(|c| matches!(c, Control::Field(_))));
}
#[test]
fn multiline_help_matches_the_actual_enter_key_and_delivery_requires_exact_version() {
    let mut c = intervention();
    assert!(c.keyboard_hint(Control::Field(0)).contains("New line"));
    let d = c.current.as_mut().unwrap();
    d.status = "resolved".into();
    d.version = 2;
    d.resolution=Some(serde_json::from_value(json!({"text":"Device connected","actor":"Human","origin":"operator","policy_digest":"p","recorded_at":"now","selected_option_id":null,"advisory":false,"answered_version":1})).unwrap());
    c.snapshot.as_mut().unwrap()["delivery"] = json!([{"task":"A","phase":"review","current":false,"delivered":true,"acknowledged":true,"decisions":[{"id":"q","version":1}],"compliance":{"q":{"status":"pass"}}}]);
    assert!(c.delivery_overview().contains("Delivery pending"));
    c.snapshot.as_mut().unwrap()["delivery"][0]["decisions"][0]["version"] = json!(2);
    assert!(c.delivery_overview().contains("context must be refreshed"));
}

#[test]
fn polling_a_different_answer_version_cannot_close_the_submitted_form() {
    for answered in [None, Some(2)] {
        let mut c = super::tests::center("high");
        let mut fresh = c.current.clone().unwrap();
        fresh.status = "resolved".into();
        fresh.version = 3;
        fresh.resolution=Some(serde_json::from_value(json!({"answered_version":answered,"text":"yes","selected_option_id":null,"actor":"operator","origin":"human_local_trust","policy_digest":"p","recorded_at":"2026-11-08T10:00:00Z"})).unwrap());
        let (tx, rx) = mpsc::channel();
        c.rx = Some(rx);
        c.last = Some(Instant::now());
        c.submitting = true;
        c.answer_in_flight = Some(("q".into(), 1));
        tx.send(Ok(
            json!({"policy":c.policy(),"decisions":[fresh],"selected_decision_id":"q"}),
        ))
        .unwrap();
        c.tick(None, false);
        assert!(c.open, "must correlate answered_version, not just status");
    }
}

#[test]
fn blocked_external_is_visible_and_cannot_look_like_a_recorded_answer() {
    let mut center = intervention();
    center.current.as_mut().unwrap().status = "blocked_external".into();
    center.snapshot.as_mut().unwrap()["decisions"] = json!([center.current.clone().unwrap()]);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
    terminal.draw(|frame| center.draw(frame)).unwrap();
    let text = crate::workspace_tests::text(terminal.backend().buffer());
    assert!(text.contains("Blocked: prerequisite unavailable"));
    assert!(text.contains("BLOCKED: external intervention"));
    assert!(!text.contains("Recorded decision"));
    assert!(!text.contains("Recorded response"));
}

#[test]
fn inbox_counts_external_requests_and_manual_approvals_without_prompting() {
    use crate::inbox::Section;
    use macc_core::coordinator::approval::PendingApproval;
    let (_tmp, mut state) = crate::workspace_tests::fixture();
    let mut center = super::tests::center("never_ask");
    let snapshot = center.snapshot.as_mut().unwrap();
    let template = snapshot["decisions"][0].clone();
    let rows = snapshot["decisions"].as_array_mut().unwrap();
    for (id, status) in [("answered", "resolved"), ("device", "blocked_external")] {
        let mut decision = template.clone();
        decision["id"] = id.into();
        decision["request"]["task_id"] = id.into();
        decision["status"] = status.into();
        rows.push(decision);
    }
    center.open = false;
    center.tick(None, false);
    assert!(!center.open);
    assert_eq!(
        center
            .inbox_rows(true)
            .iter()
            .map(|d| d.id.as_str())
            .collect::<Vec<_>>(),
        ["answered"]
    );
    state.decision_center = center;
    state.coordinator_pending_approvals = vec![PendingApproval {
        task_id: "review".into(),
        awaiting_decision: true,
        auto_prompt: false,
        ..Default::default()
    }];
    assert_eq!(crate::workbench::pending(&state), 3);
    assert_eq!(crate::inbox::count(&state), 2);
    state.inspector_index = state
        .decision_center
        .pending_task_index(&["device".into()])
        .unwrap();
    crate::inbox::open(&mut state);
    assert_eq!(state.decision_center.current.as_ref().unwrap().id, "device");
    assert!(state.decision_center.attempt_send(false).is_none());
    state.decision_center.open = false;
    state.sync_approval_window();
    assert!(state.approval_window.is_none());
    state.inbox_section = Section::Approvals;
    state.inspector_index = 0;
    crate::inbox::open(&mut state);
    state.sync_approval_window();
    assert_eq!(
        state.approval_window.as_ref().unwrap().gate.task_id,
        "review"
    );
    state.coordinator_pending_approvals.clear();
    state.sync_approval_window();
    assert!(state.approval_window.is_none());
}

#[test]
fn custom_intervention_starts_with_text_and_sends_without_structured_claims() {
    let mut c = intervention();
    assert!(c.controls()[0] == Control::Note);
    let text = "Use the current configuration.\nDefer Windows checks and report.";
    for ch in text.chars() {
        c.key_event(if ch == '\n' {
            KeyCode::Enter
        } else {
            KeyCode::Char(ch)
        });
    }
    c.key_event(KeyCode::Tab);
    assert!(c.controls()[c.focus] == Control::Send);
    let Some(Action::Answer {
        response_mode,
        text: sent,
        fields,
        option,
        apply_patch,
        ..
    }) = c.key_event(KeyCode::Enter)
    else {
        panic!("a neutral custom answer needs no fake evidence");
    };
    assert_eq!(response_mode, dm::AnswerMode::Custom);
    assert_eq!(sent, text);
    assert!(fields.is_empty());
    assert!(option.is_none());
    assert!(!apply_patch);
}

#[test]
fn defer_shortcut_preserves_text_and_attachments_and_requires_send() {
    let mut c = intervention();
    c.drafts.entry("q@1".into()).or_default().text = "My exact instruction".into();
    c.drafts
        .get_mut("q@1")
        .unwrap()
        .artifacts
        .push(dm::ArtifactRef {
            id: "proof".into(),
            digest: "digest".into(),
        });
    c.quick_menu = true;
    c.menu_index = 15;
    assert!(c.key_event(KeyCode::Enter).is_none());
    assert!(c.controls()[c.focus] == Control::Note);
    assert_eq!(c.drafts["q@1"].text, "My exact instruction");
    assert_eq!(c.drafts["q@1"].effects, dm::AnswerEffects::Replan);
    assert_eq!(c.drafts["q@1"].answer_mode(), dm::AnswerMode::Custom);
    assert_eq!(c.drafts["q@1"].artifacts[0].id, "proof");
    assert!(c.message.contains("not passed checks"));
    c.drafts.get_mut("q@1").unwrap().text.clear();
    c.defer_verification();
    assert!(c.drafts["q@1"]
        .text
        .contains("Do not mark deferred checks as passed"));
}

#[test]
fn custom_form_has_no_classification_steps_and_keeps_draft_on_escape() {
    let mut c = intervention();
    c.key_event(KeyCode::Char('é'));
    for (width, height) in [(40, 12), (80, 24), (110, 36)] {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| c.draw(frame)).unwrap();
        let text = crate::workspace_tests::text(terminal.backend().buffer());
        assert!(!text.contains("Step 1/"));
        assert!(!text.contains("Action completed"));
        assert!(text.contains("Send"), "{width}x{height}: {text}");
    }
    c.key_event(KeyCode::Esc);
    assert_eq!(c.drafts["q@1"].text, "é");
}

#[test]
fn supervisor_progress_matches_the_answer_not_later_graph_version() {
    let mut c = intervention();
    let d = c.current.as_mut().unwrap();
    d.version = 4;
    d.resolution = Some(serde_json::from_value(json!({"text":"Use current config","actor":"Human","origin":"operator","policy_digest":"p","recorded_at":"now","selected_option_id":null,"answered_version":2})).unwrap());
    c.snapshot.as_mut().unwrap()["supervisor_responses"] = json!([
        {"id":"old","decision_id":"q","answer_version":1,"status":"applied","interpretation":"Obsolete interpretation"},
        {"id":"new","decision_id":"q","answer_version":3,"status":"awaiting_approval","recorded_at":"recorded time","delivered_at":"delivered time","acknowledged_at":"ack time","applied_at":null,"proposal_decision_id":"proposal-2"}
    ]);
    let text = c.delivery_overview();
    assert!(text.contains("Recipient: supervisor | awaiting_approval"));
    assert!(text.contains("Delivered: delivered time"));
    assert!(text.contains("ACK: ack time"));
    assert!(text.contains("Effects applied: pending"));
    assert!(text.contains("proposal-2"));
    assert!(!text.contains("Obsolete interpretation"));
    assert!(text.contains("Recipient: worker"));
    let original = serde_json::to_value(&c.current).unwrap();
    let record = &mut c.snapshot.as_mut().unwrap()["supervisor_responses"][1];
    record["original"] = original;
    record["answer_version"] = json!(6);
    c.current.as_mut().unwrap().version = 7;
    assert!(c.delivery_overview().contains("ACK: ack time"));
    c.snapshot.as_mut().unwrap()["supervisor_responses"][1]["resume"] = json!([
        {"plan_id":"p","task_id":"A","graph_version":2,"status":"needs_review","reason":"Review retained work","worker_started_at":null,"acknowledged_at":null}
    ]);
    let delivery = c.delivery_overview();
    assert!(delivery.contains("Worker A / plan v2: needs_review"));
    assert!(delivery.contains("Review retained work"));
    assert!(delivery.contains("Worker started: not observed | Context ACK observed: pending"));
    let original = serde_json::to_value(c.current.as_ref().unwrap()).unwrap();
    c.snapshot.as_mut().unwrap()["project_instructions"] = json!([
        {"id":"project-rule", "version":3, "original":original}
    ]);
    c.snapshot.as_mut().unwrap()["project_instruction_plans"] = json!([
        {"directive_id":"project-rule","directive_version":3,"source":"future.json","status":"error","detail":"Source changed; review its diff","response_id":null},
        {"directive_id":"obsolete","directive_version":1,"source":"old.json","status":"error","detail":"Old response"}
    ]);
    let delivery = c.delivery_overview();
    assert!(delivery.contains("Project instruction: 1 PRD result(s)"));
    assert!(delivery.contains("future.json: error | Source changed; review its diff"));
    assert!(!delivery.contains("old.json"));
    c.current
        .as_mut()
        .unwrap()
        .resolution
        .as_mut()
        .unwrap()
        .text = "Replacement".into();
    assert!(!c.delivery_overview().contains("ACK: ack time"));
}

#[test]
fn explicit_structured_deferral_without_options_still_has_send() {
    let mut c = intervention();
    c.quick_menu = true;
    c.menu_index = 14;
    c.key_event(KeyCode::Enter);
    assert!(c.controls()[c.focus] == Control::Send);
    let Some(Action::Answer {
        response_mode,
        fields,
        ..
    }) = c.key_event(KeyCode::Enter)
    else {
        panic!("a structured deferral must remain sendable");
    };
    assert_eq!(response_mode, dm::AnswerMode::Structured);
    assert_eq!(fields[dm::RESPONSE_MODE], "defer_observation");
    assert!(!fields.contains_key("performed"));
}

#[test]
fn enter_on_custom_suggestion_never_opens_the_response_type_wizard() {
    let mut c = intervention();
    c.current.as_mut().unwrap().request.options = serde_json::from_value(json!([
        {"id":"ready","label":"Worker ready","intervention_response":"completed"}
    ]))
    .unwrap();
    c.quick_menu = true;
    c.menu_index = 16;
    c.key_event(KeyCode::Enter);
    assert!(c.controls()[c.focus] == Control::Option);
    c.key_event(KeyCode::Enter);
    assert!(c.controls()[c.focus] == Control::Note);
    assert!(!c.controls().contains(&Control::Mode));
    assert!(!c
        .controls()
        .iter()
        .any(|control| matches!(control, Control::Field(_))));
    assert!(c.is_custom());
}
#[test]
fn secure_instruction_draft_is_restored_without_sending_or_replacing_local_edits() {
    let mut c = super::tests::center("high");
    let exact = "  Use the current configuration.\nKeep verification pending.  ";
    let mut snapshot = c.snapshot.clone().unwrap();
    snapshot["policy"]["trust_mode"] = serde_json::json!("secure_approval");
    snapshot["decisions"][0]["request"]["response_draft"] = serde_json::json!(exact);
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(Ok(snapshot.clone())).unwrap();
    c.rx = Some(rx);
    c.tick(None, false);
    assert_eq!(c.drafts["q@1"].text, exact);
    assert_eq!(c.drafts["q@1"].response_mode, Some(dm::AnswerMode::Custom));
    assert!(c.current.as_ref().unwrap().resolution.is_none());
    c.drafts.get_mut("q@1").unwrap().text = "Operator edits".into();
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(Ok(snapshot)).unwrap();
    c.rx = Some(rx);
    c.tick(None, false);
    assert_eq!(c.drafts["q@1"].text, "Operator edits");
}
