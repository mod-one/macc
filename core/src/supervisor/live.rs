//! Live view of the supervisor's current intervention, shared by all clients.
//!
//! The supervisor is not a coordinator task: it never enters the task registry
//! or its counts. Clients show it as its own row beside the live tasks.
use super::cleanup::Cleanup;
use crate::ProjectPaths;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod response_activity;
mod responses;

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SupervisorWorkKind {
    #[default]
    Repair,
    Response,
}

/// Phases during which the supervisor is working on an incident.
const ACTIVE: &[&str] = &[
    "detected",
    "diagnosing",
    "repairing",
    "validating",
    "verifying",
    "integrating",
    "requeuing",
    "restarting",
    "restart_requested",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupervisorLive {
    #[serde(default)]
    pub kind: SupervisorWorkKind,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub plan_id: Option<String>,
    #[serde(default)]
    pub spawned_at: Option<String>,
    #[serde(default)]
    pub prompt_delivered_at: Option<String>,
    #[serde(default)]
    pub last_heartbeat: Option<String>,
    /// The supervisor process is alive.
    pub running: bool,
    /// An intervention is in progress right now.
    pub active: bool,
    pub status: String,
    pub attempt: u64,
    pub incident_id: String,
    /// Original coordinator run for a retained response. Distinct from a repair incident.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_impact: Option<crate::coordinator::decisions::ResumeImpact>,
    /// Diagnosed root tasks, or the incident's candidates before diagnosis.
    pub task_ids: Vec<String>,
    pub tool: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The step in progress, in operator terms.
    pub activity: Option<String>,
    pub started_at: Option<String>,
    pub phase_started_at: Option<String>,
    pub diagnosis: Option<String>,
    /// Why an intervention that is no longer active did not recover.
    pub reason: Option<String>,
    pub next_action: Option<String>,
    pub target_branch: Option<String>,
    pub worktree: Option<String>,
    #[serde(default)]
    pub cleanup_notice: Option<String>,
    pub log_dir: Option<String>,
    /// MACC improvements recommended by the diagnosis.
    pub findings: Vec<String>,
}

impl SupervisorLive {
    /// Active interventions and cleanup notices remain visible across coordinator restarts.
    pub fn visible(&self, coordinator_running: bool) -> bool {
        self.kind == SupervisorWorkKind::Response
            || self.active
            || self.cleanup_notice.is_some()
            || !coordinator_running
    }

    /// Short label for the row's task column.
    pub fn subject(&self) -> String {
        if self.kind == SupervisorWorkKind::Response {
            return if self.task_ids.is_empty() {
                format!("response {}", self.job_id.as_deref().unwrap_or("pending"))
            } else {
                format!("response {}", self.task_ids.join(", "))
            };
        }
        if self.task_ids.is_empty() {
            format!("incident {}", self.incident_id)
        } else {
            format!("repair {}", self.task_ids.join(", "))
        }
    }
}

/// Keep a completed intervention visible when its last cleanup needs explaining.
pub fn load(paths: &ProjectPaths) -> Option<SupervisorLive> {
    let running = process_running(paths);
    let repair = std::fs::read(paths.root.join(".macc/log/supervisor/latest.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .and_then(|report| from_report(&report, running));
    let response = match responses::load(paths) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, "Cannot read supervisor response activity");
            None
        }
    };
    select(response, repair)
}

/// Observe the registered process identity without acquiring a control lock.
pub fn process_running(paths: &ProjectPaths) -> bool {
    super::instance::Instance::observed_running(&paths.root)
        .ok()
        .flatten()
        .is_some()
}

fn select(
    response: Option<SupervisorLive>,
    repair: Option<SupervisorLive>,
) -> Option<SupervisorLive> {
    // A repair in progress takes precedence over waiting responses, not over
    // a response currently being processed. Completed repairs are not a gate.
    if response.as_ref().is_some_and(|r| r.active) {
        response
    } else if repair.as_ref().is_some_and(|r| {
        r.active
            || (r.status == "escalated"
                && response.as_ref().is_some_and(|job| {
                    job.status == "resume_ready"
                        && job.resume_impact.is_none()
                        && r.phase_started_at
                            .as_ref()
                            .zip(job.phase_started_at.as_ref())
                            .is_some_and(|(stop, check)| {
                                match (
                                    chrono::DateTime::parse_from_rfc3339(stop),
                                    chrono::DateTime::parse_from_rfc3339(check),
                                ) {
                                    (Ok(stop), Ok(check)) => stop >= check,
                                    _ => false,
                                }
                            })
                }))
    }) {
        repair
    } else {
        response.or(repair)
    }
}

fn from_report(report: &Value, running: bool) -> Option<SupervisorLive> {
    let intervention = report.get("intervention")?;
    let text = |pointer: &str| {
        intervention
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let list = |pointer: &str| -> Vec<String> {
        intervention
            .pointer(pointer)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    let recorded = text("/status")?;
    let cleanup_notice = Cleanup::from_intervention(intervention)
        .filter(|outcome| !matches!(outcome, Cleanup::Removed))
        .and_then(|outcome| text("/worktree").map(|p| outcome.summary(std::path::Path::new(&p))));
    if recorded == "recovered" && cleanup_notice.is_none() {
        return None;
    }
    let in_progress = ACTIVE.contains(&recorded.as_str());
    let mut task_ids = list("/diagnosis/task_ids");
    if task_ids.is_empty() {
        task_ids = intervention
            .pointer("/incident/tasks")
            .and_then(Value::as_array)
            .map(|tasks| {
                tasks
                    .iter()
                    .filter_map(|task| task.get("id").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
    }
    // A phase recorded as in progress by a dead process is not progressing.
    let orphaned = in_progress && !running;
    Some(SupervisorLive {
        kind: SupervisorWorkKind::Repair,
        job_id: None,
        plan_id: None,
        spawned_at: report
            .pointer("/agent_activity/spawned_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
        prompt_delivered_at: report
            .pointer("/agent_activity/prompt_delivered_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
        last_heartbeat: report
            .pointer("/agent_activity/last_heartbeat")
            .or_else(|| report.pointer("/agent_activity/observed_at"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        running,
        active: in_progress && running,
        cleanup_notice,
        status: if orphaned {
            "interrupted".into()
        } else {
            recorded.clone()
        },
        attempt: intervention
            .get("attempt")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        resume_run_id: None,
        resume_impact: None,
        incident_id: text("/incident/id").unwrap_or_default(),
        task_ids,
        tool: text("/tool"),
        model: text("/model"),
        effort: text("/effort"),
        activity: text("/activity").filter(|_| in_progress && running),
        started_at: text("/started_at"),
        phase_started_at: text("/phase_started_at"),
        diagnosis: text("/diagnosis/summary"),
        reason: if orphaned {
            Some("The supervisor process stopped during this intervention".into())
        } else if in_progress || recorded == "recovered" {
            None
        } else {
            text("/detail")
        },
        next_action: if orphaned {
            Some("Run `macc supervisor start --daemon` to resume; work is kept in the supervisor worktree.".into())
        } else {
            text("/next_action")
        },
        target_branch: text("/target_branch"),
        worktree: text("/worktree"),
        log_dir: text("/log_dir"),
        findings: list("/diagnosis/macc_findings"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn report(status: &str) -> Value {
        json!({"intervention":{
            "status":status,"attempt":2,"tool":"claude","model":"test-model","effort":"high",
            "incident":{"id":"run-1-3","tasks":[{"id":"A"},{"id":"B"}]},
            "activity":"Validation 3/5: pnpm run test",
            "detail":"Validation failed: pnpm run test",
            "next_action":"Fix the failing command",
            "diagnosis":{"summary":"scope gap","task_ids":["A"],"macc_findings":["Improve X"]}
        }})
    }

    #[test]
    fn active_intervention_reports_its_step_and_diagnosed_roots() {
        let live = from_report(&report("validating"), true).unwrap();
        assert!(live.active);
        assert_eq!(live.model.as_deref(), Some("test-model"));
        assert_eq!(live.effort.as_deref(), Some("high"));
        assert_eq!(live.subject(), "repair A");
        assert_eq!(
            live.activity.as_deref(),
            Some("Validation 3/5: pnpm run test")
        );
        assert_eq!(live.reason, None);
        assert!(live.visible(true));
    }

    #[test]
    fn escalation_keeps_reason_and_next_step_until_a_coordinator_runs() {
        let live = from_report(&report("escalated"), true).unwrap();
        assert!(!live.active);
        assert_eq!(live.activity, None);
        assert_eq!(
            live.reason.as_deref(),
            Some("Validation failed: pnpm run test")
        );
        assert_eq!(live.next_action.as_deref(), Some("Fix the failing command"));
        assert!(live.visible(false));
        assert!(!live.visible(true));
    }

    #[test]
    fn a_phase_left_by_a_dead_supervisor_is_shown_as_interrupted() {
        let live = from_report(&report("repairing"), false).unwrap();
        assert!(!live.active);
        assert_eq!(live.status, "interrupted");
        assert!(live.next_action.unwrap().contains("macc supervisor start"));
    }

    #[test]
    fn recovered_retained_slot_stays_visible_after_restart() {
        let mut r = report("recovered");
        r["intervention"]["worktree"] = json!("/project/.macc/worktree/supervisor-01");
        r["intervention"]["worktree_cleanup"] = json!({"status":"retained","reason":{"kind":"untracked_file","path":".codex/config.toml"}});
        let live = from_report(&r, true).unwrap();
        assert!(live.visible(true));
        assert!(!live.active);
        assert!(live
            .cleanup_notice
            .unwrap()
            .contains("supervisor-01 retained · untracked file"));
        r["intervention"]["worktree_cleanup"] = json!({"status":"removed"});
        assert!(from_report(&r, true).is_none());
    }

    #[test]
    fn recovered_or_absent_interventions_have_no_row() {
        assert_eq!(from_report(&report("recovered"), true), None);
        assert_eq!(from_report(&json!({"runtime_error":"x"}), true), None);
        let mut undiagnosed = report("diagnosing");
        undiagnosed["intervention"]["diagnosis"] = Value::Null;
        assert_eq!(
            from_report(&undiagnosed, true).unwrap().subject(),
            "repair A, B"
        );
    }
}
