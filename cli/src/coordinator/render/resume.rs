//! Both status commands use the incident-scoped observations supplied by core.
//! A project-wide supervisor row cannot establish the origin of a response.
use macc_core::{
    coordinator::decisions::ResumeImpact, service::run_summary::CoordinatorRunSummary,
};
use std::fmt::Write;

fn scope(impact: ResumeImpact) -> &'static str {
    match impact {
        ResumeImpact::Coordinator => "Coordinator start blocked",
        ResumeImpact::Worker => "Worker only",
    }
}

fn action(review: bool) -> &'static str {
    if review {
        "Run macc tui > [I] Inbox > [4] Reviews > Enter. Select the matching plan, task and response before opening the diff. Confirm only the reviewed checkpoint and SHA-256."
    } else {
        "Inspect the response in macc tui > [I] Inbox > [3] History."
    }
}

pub(crate) fn format_summary(summary: &CoordinatorRunSummary) -> Option<String> {
    let linked = summary.current_resume_blocker();
    let mut unlinked = summary.unlinked_for_stop().peekable();
    if linked.is_none() && unlinked.peek().is_none() {
        return None;
    }
    let mut text = String::new();
    if let Some(item) = linked {
        writeln!(text, "Current resume refusal · {}", scope(item.impact)).unwrap();
        writeln!(
            text,
            "  {} · plan {} · response {}",
            item.task_id, item.plan_id, item.job_id
        )
        .unwrap();
        writeln!(text, "  {}\n  {}", item.reason, action(item.needs_review)).unwrap();
    }
    for item in unlinked {
        writeln!(
            text,
            "Unlinked response · {} · {}",
            scope(item.impact),
            item.status
        )
        .unwrap();
        writeln!(
            text,
            "  No recorded origin. This check cannot be attributed to the displayed stop."
        )
        .unwrap();
        writeln!(
            text,
            "  {} · plan {} · response {}",
            item.task_id, item.plan_id, item.job_id
        )
        .unwrap();
        if let Some(at) = &item.checked_at {
            writeln!(text, "  Checked {at}").unwrap();
        }
        if let Some(id) = &item.checkpoint_id {
            writeln!(text, "  Checkpoint {id}").unwrap();
        }
        writeln!(
            text,
            "  {}\n  {}",
            item.reason,
            action(item.status == "needs_review")
        )
        .unwrap();
    }
    writeln!(
        text,
        "Original coordinator stop · {} · epoch {} · {}",
        summary.run_id, summary.epoch, summary.occurred_at
    )
    .unwrap();
    writeln!(
        text,
        "  {} · {}",
        summary.headline,
        summary.error_code.as_deref().unwrap_or(&summary.status)
    )
    .unwrap();
    writeln!(text, "  {}", summary.cause).unwrap();
    for condition in &summary.unmet_preconditions {
        writeln!(text, "    - {condition}").unwrap();
    }
    if !summary.dependent_task_ids.is_empty() {
        writeln!(
            text,
            "  Dependents · {}",
            summary.dependent_task_ids.join(", ")
        )
        .unwrap();
    }
    if summary.repeated_count > 1 {
        writeln!(text, "  Repeated {} times", summary.repeated_count).unwrap();
    }
    if let Some(note) = &summary.supervisor {
        writeln!(text, "  {} · {}", note.heading(), note.diagnosis).unwrap();
        if let Some(outcome) = &note.outcome {
            writeln!(text, "  {outcome}").unwrap();
        }
    }
    if linked.is_none() {
        writeln!(text, "  Historical advice · {}", summary.next_action).unwrap();
        if let Some(next) = summary
            .supervisor
            .as_ref()
            .and_then(|note| note.next_action.as_ref())
        {
            writeln!(text, "  Historical supervisor advice · {next}").unwrap();
        }
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn examples() -> BTreeMap<String, CoordinatorRunSummary> {
        serde_json::from_str(include_str!(
            "../../../../core/tests/fixtures/resume_summaries.json"
        ))
        .unwrap()
    }

    #[test]
    fn legacy_response_stays_separate_from_historical_advice() {
        let cases = examples();
        let text = format_summary(&cases["legacy"]).unwrap();
        assert!(text.contains("Unlinked response · Coordinator start blocked"));
        assert!(text.contains("No recorded origin"));
        assert!(text.contains("capture in progress"));
        assert!(text.find("capture in progress") < text.find("E902"));
        assert!(text.contains("Historical advice · Retry original task"));
        assert!(!text.contains("Current resume refusal"));
        assert!(!text.contains("foreign"));
    }

    #[test]
    fn scopes_review_and_suppresses_only_correlated_advice() {
        let cases = examples();
        for (case, label) in [
            ("worker", "Worker only"),
            ("coordinator", "Coordinator start blocked"),
        ] {
            let text = format_summary(&cases[case]).unwrap();
            assert!(text.contains(&format!("Current resume refusal · {label}")));
            assert!(text.contains("Original coordinator stop") && text.contains("E902"));
            assert!(text.contains("macc tui > [I] Inbox > [4] Reviews > Enter"));
            assert!(
                !text.contains("Retry original task") && !text.contains("Old supervisor action")
            );
            assert!(!text.contains("foreign"));
        }
        let text = format_summary(&cases["coordinator"]).unwrap();
        assert!(text.contains("Unlinked response · Worker only"));
        assert!(text.contains("Checkpoint kept-1"));
    }

    #[test]
    fn stale_or_foreign_observations_do_not_change_the_stop() {
        let cases = examples();
        assert!(format_summary(&cases["foreign"]).is_none());
        let mut summary = cases["worker"].clone();
        for change in ["run", "epoch", "task", "status"] {
            summary.clone_from(&cases["worker"]);
            match change {
                "run" => summary.run_id = "other".into(),
                "epoch" => summary.epoch += 1,
                "task" => summary.task_id = Some("other".into()),
                _ => summary.status = "running".into(),
            }
            assert!(format_summary(&summary).is_none());
        }
    }
}
