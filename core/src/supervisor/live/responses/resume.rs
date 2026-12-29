//! Consume recorded resume observations; never refresh recovery state on a read.
use crate::coordinator::decisions::{ResponseResume, SupervisedResponse};

pub(super) fn pending(job: &SupervisedResponse) -> Option<&ResponseResume> {
    if !matches!(job.status.as_str(), "applied" | "no_change") {
        return None;
    }
    job.resume
        .iter()
        .filter(|item| item.plan_id == job.plan_id)
        .filter(|item| {
            !matches!(
                item.status.as_str(),
                "context_acknowledged" | "not_required" | "superseded"
            )
        })
        .max_by_key(|item| match item.status.as_str() {
            "needs_review" => 6,
            "blocked" | "waiting_resource" => 5,
            "pending" => 4,
            "ready" => 3,
            "worker_started" => 2,
            _ => 1,
        })
}

pub(super) fn status(item: &ResponseResume) -> &str {
    match item.status.as_str() {
        "needs_review" => "resume_needs_review",
        "blocked" => "resume_blocked",
        "ready" => "resume_ready",
        "pending" => "resume_pending",
        other => other,
    }
}
