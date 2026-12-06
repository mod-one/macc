//! Presentation shared by CLI and HTTP; decision semantics remain in core.
use macc_core::{coordinator::decisions as dm, Result};
use serde_json::{json, Value};

pub(crate) fn response_mode(explicit: Option<&str>, structured: bool) -> Result<dm::AnswerMode> {
    match explicit {
        Some("custom") => Ok(dm::AnswerMode::Custom),
        Some("structured") => Ok(dm::AnswerMode::Structured),
        Some(_) => Err(dm::error("Response mode must be custom or structured")),
        None if structured => Ok(dm::AnswerMode::Structured),
        None => Ok(dm::AnswerMode::Custom),
    }
}

pub(crate) fn answer_result(decision: &dm::Decision) -> Value {
    let mut value = json!(decision);
    if let Some(notice) = decision.publication_notice() {
        value["message"] = json!(format!(
            "{notice}. Inspect the diff with macc decisions show {}.",
            decision.id
        ));
        return value;
    }
    value["message"] = json!(match decision.status.as_str() {
        "awaiting_supervisor" => "Response recorded. Waiting for the supervisor to interpret the instruction and prepare authorized effects; no task has been unblocked by this response.",
        "awaiting_effects" => "Response recorded. Plan effects are pending; recording an answer does not apply them.",
        _ => "Response recorded. Consult delivery receipts and applied effects separately; recording an answer does not prove a check passed.",
    });
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        action: super::super::Action,
    }

    #[test]
    fn text_is_custom_and_explicit_structured_inputs_are_not_inferred_as_custom() {
        assert_eq!(response_mode(None, false).unwrap(), dm::AnswerMode::Custom);
        assert_eq!(
            response_mode(None, true).unwrap(),
            dm::AnswerMode::Structured
        );
        assert_eq!(
            response_mode(Some("structured"), false).unwrap(),
            dm::AnswerMode::Structured
        );
        // Keep explicit intent; core rejects contradictory fields instead of converting it.
        assert_eq!(
            response_mode(Some("custom"), true).unwrap(),
            dm::AnswerMode::Custom
        );
        assert!(response_mode(Some("completed"), false).is_err());
    }

    #[test]
    fn answer_arguments_accept_both_modes_without_rewriting_text() {
        let text = "  Use the current configuration.\nReport deferred checks.  ";
        for mode in ["custom", "structured"] {
            let cli = Cli::try_parse_from([
                "macc-decisions",
                "answer",
                "D",
                "--version",
                "1",
                "--text",
                text,
                "--response-mode",
                mode,
            ])
            .unwrap();
            let super::super::Action::Answer {
                text: actual,
                response_mode,
                ..
            } = cli.action
            else {
                panic!("expected answer")
            };
            assert_eq!(actual, text);
            assert_eq!(response_mode.as_deref(), Some(mode));
        }
        assert!(Cli::try_parse_from([
            "macc-decisions",
            "answer",
            "D",
            "--version",
            "1",
            "--response-mode",
            "completed",
        ])
        .is_err());
    }

    #[test]
    fn recorded_result_preserves_decision_identity_and_pending_effects() {
        let decision: dm::Decision = serde_json::from_value(json!({
            "id":"D", "plan_id":"P", "version":2, "status":"awaiting_supervisor",
            "request":{"idempotency_key":"answer", "task_id":"T", "question":"Use current config?"},
            "effective_risk":"low", "resolution":null, "created_at":"2026-12-02T00:00:00Z",
            "subject_digest":"digest"
        }))
        .unwrap();
        let result = answer_result(&decision);
        assert_eq!(result["id"], "D");
        assert_eq!(result["version"], 2);
        assert_eq!(result["status"], "awaiting_supervisor");
        assert!(result["message"]
            .as_str()
            .unwrap()
            .contains("no task has been unblocked"));
    }
}
