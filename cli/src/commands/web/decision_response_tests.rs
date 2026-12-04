use super::*;

#[test]
fn api_accepts_explicit_modes_and_leaves_missing_mode_neutral() {
    for mode in [None, Some("custom"), Some("structured")] {
        let text = "  Use current config.\nDo not claim Windows checks passed.\n";
        let mut payload = json!({"action":"answer", "id":"D", "version":1, "text":text});
        if let Some(mode) = mode {
            payload["response_mode"] = json!(mode);
        }
        let action: Mutation = serde_json::from_value(payload).unwrap();
        let Mutation::Answer {
            text: actual,
            response_mode,
            fields,
            option,
            ..
        } = action
        else {
            panic!("expected answer")
        };
        assert_eq!(actual, text);
        assert!(fields.is_empty());
        assert!(option.is_none());
        assert_eq!(
            response_mode,
            mode.map(|m| if m == "custom" {
                dm::AnswerMode::Custom
            } else {
                dm::AnswerMode::Structured
            })
        );
    }
}

#[test]
fn api_rejects_unknown_mode_instead_of_inventing_completed() {
    let payload = json!({"action":"answer", "id":"D", "version":1, "text":"hello", "response_mode":"completed"});
    assert!(serde_json::from_value::<Mutation>(payload).is_err());
}

#[test]
fn instruction_is_distinct_from_evidence_and_preserves_both() {
    let instruction = "  Implement using existing configuration.\nKeep verification pending.  ";
    let evidence = "Windows 22H2\nNative verification not performed.\n";
    let action: Mutation = serde_json::from_value(json!({
        "action":"unblock_instruction", "task_id":"T", "instruction":instruction, "evidence":evidence,
    })).unwrap();
    let Mutation::UnblockInstruction {
        task_id,
        instruction: actual,
        evidence: actual_evidence,
        instruction_scope,
    } = action
    else {
        panic!("expected instruction")
    };
    assert_eq!(task_id, "T");
    assert_eq!(instruction_scope, dm::InstructionScope::Task);
    assert_eq!(actual, instruction);
    assert_eq!(actual_evidence, evidence);
    assert!(serde_json::from_value::<Mutation>(
        json!({"action":"unblock_instruction", "task_id":"T", "evidence":"Observation only"})
    )
    .is_err());
}
