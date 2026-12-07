//! Flag decisions stuck in an intermediate state.
//!
//! `investigating`, `awaiting_supervisor`, `awaiting_effects`… are meant to be
//! transient: some native step moves them on. When that step never comes (a
//! policy that never asks, a stopped supervisor, a parked planner), nothing
//! else reports them and the run waits silently. Past [`STALL_SECONDS`] they are
//! surfaced in the Inbox with an explanation.
use chrono::{DateTime, Utc};

/// Age after which an intermediate decision is reported as stalled.
pub const STALL_SECONDS: i64 = 30 * 60;

const INTERMEDIATE: &[&str] = &[
    "investigating",
    "investigating_requested",
    "awaiting_supervisor",
    "awaiting_effects",
    "waiting_dependency",
];

/// Why a decision with this `status`, created at `created_at`, looks stuck.
pub fn stall_reason(status: &str, created_at: &str, now: DateTime<Utc>) -> Option<String> {
    if !INTERMEDIATE.contains(&status) {
        return None;
    }
    let created = DateTime::parse_from_rfc3339(created_at).ok()?;
    let minutes = now.signed_duration_since(created).num_minutes();
    if minutes * 60 < STALL_SECONDS {
        return None;
    }
    let next = match status {
        "investigating" | "investigating_requested" => {
            "no investigation resolved it and it was never asked; answer it here, or withdraw it"
        }
        "awaiting_supervisor" => {
            "the supervisor has not reconciled it; check that the supervisor is running (`macc supervisor start`), or withdraw it"
        }
        "awaiting_effects" => {
            "its plan revision was never prepared; inspect the owner task with `macc coordinator status`"
        }
        _ => "the decision it depends on is still open; resolve that one first",
    };
    Some(format!("Stalled: {status} for {minutes} min; {next}"))
}

/// [`stall_reason`] for a decision serialized in a snapshot.
pub fn stall_reason_json(decision: &serde_json::Value, now: DateTime<Utc>) -> Option<String> {
    stall_reason(
        decision["status"].as_str()?,
        decision["created_at"].as_str()?,
        now,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_old_intermediate_decisions_are_stalled() {
        let now = DateTime::parse_from_rfc3339("2026-12-07T20:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let reason = stall_reason("investigating", "2026-12-07T19:52:07Z", now).unwrap();
        assert!(reason.contains("investigating for 37 min"), "{reason}");
        assert!(stall_reason("investigating", "2026-12-07T19:00:00Z", now)
            .unwrap()
            .contains("answer it here"));
        assert!(stall_reason("investigating", "2026-12-07T20:20:00Z", now).is_none());
        assert!(stall_reason("pending_human", "2026-12-07T10:00:00Z", now).is_none());
        assert!(stall_reason("resolved", "2026-12-07T10:00:00Z", now).is_none());
        assert!(
            stall_reason("awaiting_supervisor", "2026-12-07T19:00:00Z", now)
                .unwrap()
                .contains("macc supervisor start")
        );
    }
}
