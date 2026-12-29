//! Read durable response jobs without reconciling, locking or creating a store.
use super::{response_activity::ResponseActivity, SupervisorLive, SupervisorWorkKind};
use crate::{
    coordinator::decisions::{Store, SupervisedResponse},
    ProjectPaths, Result,
};
use serde_json::Value;

mod liveness;
mod resume;

pub(super) fn load(paths: &ProjectPaths) -> Result<Option<SupervisorLive>> {
    let current = crate::supervisor::instance::Instance::observed_running(&paths.root)?;
    let Some(store) = Store::inspect_registered(&paths.root)? else {
        return Ok(None);
    };
    let jobs = store.supervisor_responses()?;
    let registry = crate::coordinator::decisions::registry(&paths.root).ok();
    let active_plan = registry
        .as_ref()
        .and_then(|r| r.extra.get("decision_plan_id"))
        .and_then(Value::as_str);
    let selected = select(&jobs, active_plan);
    selected
        .map(|job| {
            let (activity, notice) = match ResponseActivity::read(&paths.root, job) {
                Ok(activity) => (activity, None),
                Err(error) => {
                    tracing::warn!(job_id=%job.id, %error, "Cannot read response execution details");
                    (None, Some(format!("Execution details unavailable: {error}")))
                }
            };
            let agent = activity
                .as_ref()
                .and_then(|a| std::fs::read(a.log_dir.join("agent-status.json")).ok())
                .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok());
            let mut live = from_job(job, activity.as_ref(), agent.as_ref(), current.as_ref());
            if let Some(item) = resume::pending(job).filter(|item| item.blocked()) {
                live.resume_impact = store.resume_impact(job, item).unwrap_or_else(|error| {
                    tracing::warn!(%error, "Cannot verify response launch scope");
                    None
                });
                if let Some(impact) = live.resume_impact {
                    use crate::coordinator::decisions::ResumeImpact;
                    live.activity = Some(match impact {
                        ResumeImpact::Coordinator => "Coordinator start blocked by this plan",
                        ResumeImpact::Worker => "Worker blocked. Independent tasks may run",
                    }.into());
                }
            }
            if let Some(notice) = notice {
                live.reason = Some(match live.reason { Some(reason) => format!("{reason}; {notice}"), None => notice });
            }
            Ok(live)
        })
        .transpose()
}

fn select<'a>(
    jobs: &'a [SupervisedResponse],
    plan: Option<&str>,
) -> Option<&'a SupervisedResponse> {
    jobs.iter()
        .filter(|job| visible(job))
        .filter(|job| resume::pending(job).is_none() || plan.is_none_or(|id| job.plan_id == id))
        .max_by_key(|job| {
            (
                matches!(job.status.as_str(), "processing" | "applying"),
                plan.is_some_and(|id| job.plan_id == id),
                resume::pending(job).is_some_and(|r| r.blocked()),
                job.recorded_at.as_str(),
            )
        })
}

fn visible(job: &SupervisedResponse) -> bool {
    // Finished responses remain in the Inbox history. Only outstanding
    // work (including an actual retained resume) belongs in Live Tasks.
    resume::pending(job).is_some()
        || !matches!(job.status.as_str(), "applied" | "superseded" | "no_change")
}

fn from_job(
    job: &SupervisedResponse,
    activity: Option<&ResponseActivity>,
    agent: Option<&Value>,
    current: Option<&crate::supervisor::instance::Instance>,
) -> SupervisorLive {
    let running = current.is_some();
    let observation = liveness::observe(job, activity, agent, current, chrono::Utc::now());
    let active = observation == liveness::Observation::Active;
    let agent_text = |field: &str| {
        agent
            .and_then(|v| v.get(field))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let resume = resume::pending(job);
    let status = if let Some(resume) = resume {
        resume::status(resume)
    } else if let Some(status) = observation.status() {
        status
    } else if job.status == "processing"
        && (activity.is_some_and(|a| a.phase == "validating")
            || agent_text("state").as_deref() == Some("exited"))
    {
        "validating"
    } else if job.status == "processing"
        && agent_text("prompt_delivered_at").is_some()
        && matches!(
            agent_text("state").as_deref(),
            Some("running" | "prompt_delivered")
        )
    {
        "analyzing"
    } else {
        job.status.as_str()
    };
    let mut task_ids = job.original.request.affected_tasks.clone();
    task_ids.push(job.original.request.task_id.clone());
    task_ids.retain(|id| !id.is_empty());
    if let Some(item) = resume {
        task_ids = vec![item.task_id.clone()];
    }
    task_ids.sort();
    task_ids.dedup();
    let activity_label = match status {
        "queued" => "Response queued; no effects applied",
        "processing" => "Preparing response analysis; provider delivery not yet confirmed",
        "analyzing" => {
            "Analyzing the operator response; result pending (heartbeat is not proof of progress)"
        }
        "validating" => "Checking the proposed response effects; no worker restart confirmed",
        "applying" => "Applying authorized response effects; worker restart not confirmed",
        "awaiting_approval" => "Waiting for approval of the proposed effects",
        "waiting_observation" => "Response retained; current execution is not verified",
        "interrupted" => "Response execution interrupted; waiting for native recovery",
        "resume_blocked" | "resume_needs_review" => {
            "Recorded resume issue. Current launch impact unverified"
        }
        "resume_pending" => "Plan effects applied; resume checks not yet complete",
        "resume_ready" => "Plan effects applied; resume checks passed, worker start not observed",
        "worker_started" => "Worker started; revised context acknowledgement not yet observed",
        "waiting_resource" => "Plan effects applied. Checkpoint access is temporarily busy",
        "waiting_external" | "waiting_dependency" | "waiting_turn" => {
            "Plan effects applied; affected work is waiting, not completed"
        }
        _ => "Response retained; inspect its recorded cause",
    };
    SupervisorLive {
        kind: SupervisorWorkKind::Response,
        job_id: Some(job.id.clone()),
        plan_id: Some(job.plan_id.clone()),
        spawned_at: agent_text("spawned_at"),
        prompt_delivered_at: agent_text("prompt_delivered_at"),
        last_heartbeat: agent_text("last_heartbeat").or_else(|| agent_text("observed_at")),
        running, active, status: status.into(), attempt: u64::from(job.attempts),
        incident_id: String::new(), task_ids,
        resume_run_id: resume.and_then(|item|item.origin_run_id.clone()),
        resume_impact: None,
        tool: activity.map(|a| a.tool.clone()), model: activity.map(|a| a.model.clone()), effort: activity.map(|a| a.effort.clone()),
        activity: Some(if job.status == "no_change" {
            activity_label.replace("Plan effects applied", "Response context retained")
        } else { activity_label.into() }),
        started_at: Some(activity.map_or(&job.recorded_at, |a| &a.started_at).clone()),
        phase_started_at: if status == "analyzing" { agent_text("prompt_delivered_at") }
            else if let Some(resume) = resume { resume.checked_at.clone() }
            else if status == "applying" { job.acknowledged_at.clone() }
            else { activity.map(|a| a.phase_started_at.clone()) },
        diagnosis: (!job.interpretation.is_empty()).then(|| job.interpretation.clone()),
        reason: if let Some(resume) = resume { resume.reason.as_ref().map(|reason| format!("{}: {reason}", resume.task_id)) }
            else if let Some(reason) = observation.reason() { Some(reason.into()) }
            else { (!active && !job.detail.is_empty()).then(|| job.detail.clone()) },
        next_action: Some(match status {
            "queued" if !running => "Start the supervisor to process the recorded response",
            "queued" | "processing" | "analyzing" | "validating" | "applying" => "Follow the response activity; do not resend the same instruction",
            "awaiting_approval" => "Open Inbox and review the proposed effects",
            "resume_needs_review" => "Open the response delivery details and review the retained-work diff; the plan decision does not need to be repeated",
            "waiting_resource" => "Retry the resume check when checkpoint access is available. The decision is recorded.",
            "resume_blocked" => "Inspect response delivery details and resolve the restart blocker. The answer is recorded. Do not resend it.",
            "resume_pending" | "resume_ready" | "worker_started" => "Follow the response delivery details; applied effects are not proof of worker completion",
            "interrupted" | "waiting_observation" if running => "Inspect the retained response logs; a new supervisor has not yet verified or reclaimed this invocation",
            "interrupted" | "waiting_observation" => "Inspect the response logs, then start the supervisor; the response and retained work are preserved",
            _ => "Open Inbox and inspect the response outcome before retrying",
        }.into()),
        target_branch: None, worktree: activity.and_then(|a| a.worktree.as_ref()).map(|p| p.display().to_string()),
        cleanup_notice: None, log_dir: activity.map(|a| a.log_dir.display().to_string()), findings: vec![],
    }
}

#[cfg(test)]
mod tests;
