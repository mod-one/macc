use super::{interaction::Control, *};

fn center() -> Center {
    let mut center = super::tests::center("high");
    let decision = center.current.as_mut().unwrap();
    decision.request.topic = Some("supervisor-response:original-answer".into());
    decision.request.recommended_option_id = Some("apply".into());
    decision.request.options = serde_json::from_value(json!([{
        "id":"apply", "label":"Apply proposed changes", "consequences":["Verification remains required before release"],
        "proposed_patch":{"plan_id":"p","base_graph_version":1,"idempotency_key":"effects",
            "reason":"Keep Windows verification outstanding", "operations":[{"op":"add_task","task":{"id":"VERIFY-WINDOWS","title":"Windows verification"}}]}
    }])).unwrap();
    decision.request.context = json!({
        "source_decision":{"id":"original","version":2},
        "original_response":{"text":"  Use the current configuration.\nKeep verification pending.  "},
        "proposal":{"action":"replan","acknowledgement":"exact-response-digest",
            "interpretation":"Preserve verification obligations",
            "patch":decision.request.options[0].proposed_patch}
    }).to_string();
    center.snapshot.as_mut().unwrap()["decisions"] = json!([decision.clone()]);
    center
}

#[test]
fn recommended_consequence_proposal_does_not_change_neutral_text_into_approval() {
    let mut c = center();
    assert!(c.controls()[0] == Control::Note);
    assert!(c.controls().contains(&Control::Proposal));
    for ch in "Please explain before applying".chars() {
        c.key_event(KeyCode::Char(ch));
    }
    let Some(Action::Answer {
        response_mode,
        option,
        apply_patch,
        fields,
        ..
    }) = c.attempt_send(false)
    else {
        panic!("a neutral response stays sendable");
    };
    assert_eq!(response_mode, dm::AnswerMode::Custom);
    assert!(option.is_none());
    assert!(!apply_patch);
    assert!(fields.is_empty());
}

#[test]
fn exact_supervisor_proposal_can_be_reviewed_and_approved_without_more_wizard() {
    let mut c = center();
    c.key_event(KeyCode::Tab);
    assert!(c.controls()[c.focus] == Control::Proposal);
    assert!(c.key_event(KeyCode::Enter).is_none());
    assert!(c.reviewing_patch);
    assert!(!c.patch_accept);
    assert!(!c.quick_menu);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 50)).unwrap();
    terminal.draw(|frame| c.draw(frame)).unwrap();
    let text = crate::workspace_tests::text(terminal.backend().buffer());
    assert!(text.contains("VERIFY-WINDOWS"));
    assert!(text.contains("Apply proposed changes"));
    c.key_event(KeyCode::Enter); // Back is the default, never approval.
    assert!(c.drafts.get("q@1").is_none_or(|draft| !draft.apply_patch));
    c.key_event(KeyCode::Enter); // Review again.
    c.key_event(KeyCode::Tab); // Explicitly choose Apply proposed changes.
    assert!(c.key_event(KeyCode::Enter).is_none());
    assert!(c.controls()[c.focus] == Control::Send);
    assert!(!c.quick_menu);
    let Some(Action::Answer {
        response_mode,
        option,
        apply_patch,
        fields,
        ..
    }) = c.key_event(KeyCode::Enter)
    else {
        panic!("Send records the explicit approval");
    };
    assert_eq!(response_mode, dm::AnswerMode::Structured);
    assert_eq!(option.as_deref(), Some("apply"));
    assert!(apply_patch);
    assert!(fields.is_empty());
}

fn configuration_center(combined: bool) -> Center {
    let mut c = center();
    let decision = c.current.as_mut().unwrap();
    let mut context: Value = serde_json::from_str(&decision.request.context).unwrap();
    context["proposal"]["configuration"] = json!({
        "expected_revision":"configuration-revision-42",
        "changes":{"/automation/coordinator/max_parallel":2,"/tools/config/fixture-tool/model":"reviewed-model"}
    });
    if !combined {
        context["proposal"]["action"] = json!("context");
        context["proposal"]["patch"] = Value::Null;
        decision.request.options[0].proposed_patch = None;
    }
    decision.request.context = context.to_string();
    c.snapshot.as_mut().unwrap()["decisions"] = json!([decision.clone()]);
    c
}

#[test]
fn configuration_only_and_combined_effects_are_visible_before_explicit_send() {
    for combined in [false, true] {
        let mut c = configuration_center(combined);
        let original = c.current.as_ref().unwrap().request.context.clone();
        let exact = "  My note stays exactly as typed.\nKeep checks pending.  ";
        c.drafts.entry("q@1".into()).or_default().text = exact.into();
        assert!(c.controls().contains(&Control::Proposal));
        c.review_supervisor_proposal();
        assert!(!c.patch_accept);
        assert_eq!(c.drafts["q@1"].answer_mode(), dm::AnswerMode::Custom);
        let preview = c.supervisor_proposal_preview().unwrap();
        assert!(preview.contains("configuration-revision-42"));
        assert!(preview.contains("/automation/coordinator/max_parallel"));
        assert!(preview.contains("reviewed-model"));
        assert!(preview.contains("  Use the current configuration.\nKeep verification pending.  "));
        assert_eq!(preview.contains("VERIFY-WINDOWS"), combined);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 55)).unwrap();
        terminal.draw(|frame| c.draw(frame)).unwrap();
        let text = crate::workspace_tests::text(terminal.backend().buffer());
        assert!(text.contains("configuration-revision-42"));
        assert!(text.contains("Apply proposed changes"));
        c.key_event(KeyCode::Tab);
        assert!(c.key_event(KeyCode::Enter).is_none());
        assert_eq!(c.drafts["q@1"].text, exact);
        assert_eq!(c.current.as_ref().unwrap().request.context, original);
        let Some(Action::Answer {
            response_mode,
            option,
            apply_patch,
            text,
            fields,
            ..
        }) = c.key_event(KeyCode::Enter)
        else {
            panic!("the second explicit action sends approval");
        };
        assert_eq!(response_mode, dm::AnswerMode::Structured);
        assert_eq!(option.as_deref(), Some("apply"));
        assert_eq!(apply_patch, combined);
        assert_eq!(text, exact);
        assert!(fields.is_empty());
    }
}

#[test]
fn configuration_proposal_does_not_turn_neutral_text_into_approval() {
    let mut c = configuration_center(false);
    c.drafts.entry("q@1".into()).or_default().text = "Please explain before applying".into();
    let Some(Action::Answer {
        response_mode,
        option,
        apply_patch,
        ..
    }) = c.attempt_send(false)
    else {
        panic!("custom response stays available");
    };
    assert_eq!(response_mode, dm::AnswerMode::Custom);
    assert!(option.is_none());
    assert!(!apply_patch);
}

#[test]
fn context_only_proposal_requires_explicit_acceptance_without_implying_verified_results() {
    let mut c = configuration_center(false);
    let decision = c.current.as_mut().unwrap();
    let mut context: Value = serde_json::from_str(&decision.request.context).unwrap();
    context["proposal"]["configuration"] = Value::Null;
    context["proposal"]["interpretation"] = json!("The existing contract covers this instruction.");
    decision.request.context = context.to_string();
    let original = decision.request.context.clone();
    c.snapshot.as_mut().unwrap()["decisions"] = json!([decision.clone()]);
    let exact = "  Keep my instruction as context, not evidence.  ";
    c.drafts.entry("q@1".into()).or_default().text = exact.into();
    assert!(c.controls().contains(&Control::Proposal));
    c.review_supervisor_proposal();
    assert!(!c.patch_accept);
    assert_eq!(c.drafts["q@1"].answer_mode(), dm::AnswerMode::Custom);
    let preview = c.supervisor_proposal_preview().unwrap();
    assert!(
        preview.contains("No plan or configuration changes. No verification is marked successful.")
    );
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 30)).unwrap();
    terminal.draw(|frame| c.draw(frame)).unwrap();
    assert!(crate::workspace_tests::text(terminal.backend().buffer())
        .contains("Accept context proposal"));
    c.key_event(KeyCode::Tab);
    assert!(c.key_event(KeyCode::Enter).is_none());
    assert_eq!(c.drafts["q@1"].text, exact);
    let Some(Action::Answer {
        response_mode,
        option,
        apply_patch,
        text,
        fields,
        ..
    }) = c.key_event(KeyCode::Enter)
    else {
        panic!("a separate Send records explicit context acceptance");
    };
    assert_eq!(response_mode, dm::AnswerMode::Structured);
    assert_eq!(option.as_deref(), Some("apply"));
    assert!(!apply_patch);
    assert!(fields.is_empty());
    assert_eq!(text, exact);
    assert_eq!(c.current.as_ref().unwrap().request.context, original);
    context["proposal"]["action"] = json!("replan");
    c.current.as_mut().unwrap().request.context = context.to_string();
    assert!(c.supervisor_proposal().is_none());
}

#[test]
fn configuration_context_must_be_valid_and_match_the_current_native_request() {
    let mut c = configuration_center(true);
    let original = c.current.as_ref().unwrap().request.context.clone();
    for invalid in [
        "{broken".to_string(),
        original.replace("configuration-revision-42", ""),
    ] {
        c.current.as_mut().unwrap().request.context = invalid;
        assert!(c.supervisor_proposal().is_none());
        c.accept_supervisor_proposal();
        assert!(c.drafts.get("q@1").is_none());
    }
    c.current.as_mut().unwrap().request.context = original;
    c.review_supervisor_proposal();
    c.snapshot.as_mut().unwrap()["decisions"][0]["request"]["context"] = json!(c
        .current
        .as_ref()
        .unwrap()
        .request
        .context
        .replace("configuration-revision-42", "different-revision"));
    c.key_event(KeyCode::Tab);
    c.key_event(KeyCode::Enter);
    assert!(c.message.contains("proposal changed"));
    assert!(c.drafts.get("q@1").is_none());
}

#[test]
fn changed_proposal_cannot_be_approved_from_an_old_preview() {
    let mut c = center();
    c.review_supervisor_proposal();
    c.snapshot.as_mut().unwrap()["decisions"][0]["version"] = json!(2);
    c.key_event(KeyCode::Tab);
    c.key_event(KeyCode::Enter);
    assert!(c.message.contains("proposal changed"));
    assert!(c.drafts.get("q@1").is_none_or(|draft| !draft.apply_patch));
    assert!(c.attempt_send(false).is_none());
}

#[test]
fn apply_shortcut_requires_a_scoped_patch_and_returning_to_custom_clears_consent() {
    let mut c = center();
    c.drafts.entry("q@1".into()).or_default().text = "Keep release gated".into();
    c.accept_supervisor_proposal();
    assert!(c.drafts["q@1"].apply_patch);
    c.set_response_mode(dm::InterventionResponse::Custom);
    assert!(!c.drafts["q@1"].apply_patch);
    assert!(c.drafts["q@1"].supervisor_proposal_binding.is_none());
    assert_eq!(c.drafts["q@1"].text, "Keep release gated");
    c.current.as_mut().unwrap().request.options[0].proposed_patch = None;
    assert!(c.supervisor_proposal().is_none());
    c.current.as_mut().unwrap().request.topic = None;
    assert!(!c.controls().contains(&Control::Proposal));
}

#[test]
fn generic_apply_option_cannot_send_or_sign_without_complete_proposal_consent() {
    for combined in [false, true] {
        for command in [DecisionCommand::Submit, DecisionCommand::Challenge] {
            let mut c = configuration_center(combined);
            let draft = c.drafts.entry("q@1".into()).or_default();
            draft.response_mode = Some(dm::AnswerMode::Structured);
            draft.option = 1;
            // A persisted legacy patch-only acceptance is not full-effects consent.
            draft.apply_patch = combined;
            draft.text = "Approve the selected option".into();
            assert!(c.form_command(command).is_none());
            assert!(c.message.contains("complete current proposal"));
            assert!(c
                .attempt_send(command == DecisionCommand::Challenge)
                .is_none());
            assert_eq!(c.drafts["q@1"].text, "Approve the selected option");
        }
    }
}

#[test]
fn secondary_patch_menu_reviews_all_effects_before_approval() {
    for combined in [false, true] {
        let mut c = configuration_center(combined);
        let draft = c.drafts.entry("q@1".into()).or_default();
        draft.response_mode = Some(dm::AnswerMode::Structured);
        draft.option = 1;
        c.quick_menu = true;
        c.menu_index = 10;
        assert!(c.key_event(KeyCode::Enter).is_none());
        assert!(c.reviewing_supervisor_proposal);
        assert!(!c.patch_accept);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 55)).unwrap();
        terminal.draw(|frame| c.draw(frame)).unwrap();
        let text = crate::workspace_tests::text(terminal.backend().buffer());
        assert!(text.contains("configuration-revision-42"));
        assert!(text.contains("/automation/coordinator/max_parallel"));
        c.key_event(KeyCode::Tab);
        assert!(c.key_event(KeyCode::Enter).is_none());
        assert!(c.drafts["q@1"].supervisor_proposal_binding.is_some());
        let Some(Action::Challenge { input, .. }) = c.form_command(DecisionCommand::Challenge)
        else {
            panic!("the exact complete acceptance can be signed");
        };
        assert_eq!(input.option.as_deref(), Some("apply"));
        assert_eq!(input.apply_patch, combined);
        assert!(matches!(c.attempt_send(false), Some(Action::Answer { .. })));
    }
}

#[test]
fn patch_toggle_cannot_bypass_complete_supervisor_review() {
    let mut c = configuration_center(true);
    let draft = c.drafts.entry("q@1".into()).or_default();
    draft.response_mode = Some(dm::AnswerMode::Structured);
    draft.option = 1;
    assert!(c.form_command(DecisionCommand::TogglePatch).is_none());
    assert!(c.reviewing_supervisor_proposal);
    assert!(!c.drafts["q@1"].apply_patch);
    assert!(c.form_command(DecisionCommand::Submit).is_none());
}

#[test]
fn accepted_proposal_requires_exact_fresh_binding_at_send_and_challenge() {
    for combined in [false, true] {
        for change in ["snapshot", "request", "version", "missing", "malformed"] {
            let mut c = configuration_center(combined);
            c.accept_supervisor_proposal();
            assert!(c.supervisor_approval_ready());
            match change {
                "snapshot" => {
                    c.snapshot.as_mut().unwrap()["decisions"][0]["request"]["context"] =
                        json!("changed configuration");
                }
                "request" => {
                    let decision = c.current.as_mut().unwrap();
                    decision.request.context = decision
                        .request
                        .context
                        .replace("configuration-revision-42", "configuration-revision-43");
                    c.snapshot.as_mut().unwrap()["decisions"] = json!([decision.clone()]);
                }
                "version" => c.current.as_mut().unwrap().version += 1,
                "missing" => c.snapshot.as_mut().unwrap()["decisions"] = json!([]),
                _ => {
                    let decision = c.current.as_mut().unwrap();
                    decision.request.context = "{invalid".into();
                    c.snapshot.as_mut().unwrap()["decisions"] = json!([decision.clone()]);
                }
            }
            // Even an old draft copied to a new version cannot carry approval forward.
            let key = Center::key(c.current.as_ref().unwrap());
            let draft = c.drafts["q@1"].clone();
            c.drafts.insert(key, draft);
            assert!(
                c.form_command(DecisionCommand::Submit).is_none(),
                "{change}"
            );
            assert!(
                c.form_command(DecisionCommand::Challenge).is_none(),
                "{change}"
            );
            c.set_response_mode(dm::InterventionResponse::Custom);
            let draft = c
                .drafts
                .entry(Center::key(c.current.as_ref().unwrap()))
                .or_default();
            draft.text = "  Please explain this change.  ".into();
            assert!(draft.supervisor_proposal_binding.is_none());
            let Some(Action::Answer {
                response_mode,
                text,
                option,
                apply_patch,
                ..
            }) = c.form_command(DecisionCommand::Submit)
            else {
                panic!("a neutral explanation request remains available");
            };
            assert_eq!(response_mode, dm::AnswerMode::Custom);
            assert_eq!(text, "  Please explain this change.  ");
            assert!(option.is_none());
            assert!(!apply_patch);
        }
    }
}
