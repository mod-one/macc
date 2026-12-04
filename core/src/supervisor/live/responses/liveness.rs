//! Read-only evidence of this attempt's owner and provider, not a lease decision.
use super::{ResponseActivity, SupervisedResponse};
use crate::supervisor::{instance::Instance, live::response_activity::ProcessObservation};
use chrono::{DateTime, Utc};
use serde_json::Value;

// Providers emit every five seconds. Older observations do not prove activity.
const MAX_HEARTBEAT_AGE_SECONDS: i64 = 15;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Observation {
    Idle,
    Active,
    Interrupted(&'static str),
    Waiting(&'static str),
}

impl Observation {
    pub fn status(&self) -> Option<&'static str> {
        match self {
            Self::Interrupted(_) => Some("interrupted"),
            Self::Waiting(_) => Some("waiting_observation"),
            _ => None,
        }
    }

    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Interrupted(reason) | Self::Waiting(reason) => Some(reason),
            _ => None,
        }
    }
}

fn fresh(time: Option<&str>, since: &str, now: DateTime<Utc>) -> bool {
    let Some(time) = time.and_then(|time| DateTime::parse_from_rfc3339(time).ok()) else {
        return false;
    };
    let Ok(since) = DateTime::parse_from_rfc3339(since) else {
        return false;
    };
    let age = now.signed_duration_since(time);
    time >= since
        && age >= chrono::Duration::zero()
        && age <= chrono::Duration::seconds(MAX_HEARTBEAT_AGE_SECONDS)
}

pub(super) fn observe(
    job: &SupervisedResponse,
    activity: Option<&ResponseActivity>,
    agent: Option<&Value>,
    current: Option<&Instance>,
    now: DateTime<Utc>,
) -> Observation {
    use Observation::*;
    if !matches!(job.status.as_str(), "processing" | "applying") {
        return Idle;
    }
    let Some(current) = current else {
        return Interrupted(
            "The recorded supervisor is no longer observed running; waiting for native recovery",
        );
    };
    let Some(activity) = activity else {
        return Waiting("No verified activity for this response attempt; work is preserved");
    };
    let Some(claimant) = &activity.supervisor else {
        return Waiting(
            "This activity has no verified supervisor-instance receipt; do not infer progress",
        );
    };
    if activity.job_id != job.id
        || activity.attempt != job.attempts
        || job.owner.as_deref() != Some(activity.owner.as_str())
    {
        return Waiting("Activity does not belong to this response owner and attempt");
    }
    if claimant.instance != *current
        || claimant.process.pid != current.pid
        || !claimant.process.alive()
    {
        return Interrupted("The response belongs to a different or stopped supervisor instance; waiting for native recovery, not analyzing");
    }
    // A provider can legitimately exit before native validation/application.
    if job.status == "applying" || activity.phase == "validating" {
        return Active;
    }
    let Some(agent) = agent else {
        return if fresh(Some(&activity.phase_started_at), &activity.started_at, now) {
            Active
        } else {
            Waiting("Response preparation has no recent observation; progress is unverified")
        };
    };
    if agent["phase"] != "response"
        || !fresh(agent["observed_at"].as_str(), &activity.started_at, now)
    {
        return Waiting("Response heartbeat is missing or stale; progress is unverified");
    }
    match agent["state"].as_str() {
        Some("exited") => Active,
        Some("spawned" | "prompt_delivered" | "running") => {
            let Ok(process) =
                serde_json::from_value::<ProcessObservation>(agent["process_identity"].clone())
            else {
                return Waiting("Provider birth identity was not recorded; progress is unverified");
            };
            if agent["pid"].as_u64() != Some(u64::from(process.pid)) || !process.alive() {
                Interrupted("The recorded provider exited or its PID was reused; waiting for native recovery")
            } else {
                Active
            }
        }
        _ => Waiting(
            "Provider is no longer reporting active execution; awaiting the response outcome",
        ),
    }
}
