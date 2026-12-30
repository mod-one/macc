//! Applied plan effects and observed worker execution are separate durable facts.
use super::*;
use crate::coordinator::model::TaskRegistry;
use crate::session_store::checkpoints::recovery;
use std::path::Path;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResponseResume {
    pub plan_id: String,
    pub task_id: String,
    pub graph_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_epoch: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_claim_id: Option<String>,
    pub status: String,
    pub checked_at: Option<String>,
    pub reason: Option<String>,
    pub checkpoint_id: Option<String>,
    pub review_sha256: Option<String>,
    pub attempt_id: Option<String>,
    pub phase: Option<String>,
    pub context_digest: Option<String>,
    pub worker_started_at: Option<String>,
    pub acknowledged_at: Option<String>,
    #[serde(default)]
    pub blocks_launch: bool,
}

pub(super) fn targets(
    store: &Store,
    plan: &Plan,
    job: &SupervisedResponse,
) -> crate::Result<Vec<ResponseResume>> {
    let mut result = Vec::new();
    // Historical tracking remains readable after revocation. This is a scope
    // receipt, not authority to apply effects or dispatch work.
    let project_wide = store.project_instruction_for_response(job)?.is_some();
    // Pin the stopped attempt at publication. A later observation may already
    // see a different run. Never retrofit its identity onto a historical job.
    let registry = if matches!(job.status.as_str(), "applied" | "no_change") {
        None
    } else {
        crate::prd_queue::plan_registry::for_graph(&store.root, plan, &Default::default()).ok()
    };
    for task in graph::tasks(&plan.graph)? {
        let Some(id) = task["id"].as_str() else {
            continue;
        };
        if project_wide || store.decision_applies(plan, &job.original, id)? {
            let origin = registry
                .as_ref()
                .and_then(|r| r.find_task(id))
                .map(|t| &t.task_runtime);
            result.push(ResponseResume {
                origin_run_id: origin.and_then(|rt| rt.run_id.clone()),
                origin_epoch: origin.and_then(|rt| rt.coordinator_epoch),
                origin_claim_id: origin.and_then(|rt| rt.claim_id.clone()),
                plan_id: plan.id.clone(),
                task_id: id.into(),
                graph_version: plan.graph_version,
                status: "pending".into(),
                ..Default::default()
            });
        }
    }
    Ok(result)
}

pub fn refresh_supervised_resume(root: &Path) -> crate::Result<()> {
    if Store::inspect_registered(root)?.is_none() {
        return Ok(());
    }
    let mut store = Store::open(root)?;
    let plans: std::collections::BTreeSet<_> = store
        .supervisor_responses()?
        .into_iter()
        .filter(tracks_execution)
        .map(|job| job.plan_id)
        .collect();
    for id in plans {
        let plan = store.plan(&id)?;
        store.refresh_plan_resumes(&plan, false)?;
    }
    Ok(())
}

/// Shared by CLI/TUI/Web launches, before creating a coordinator subprocess.
pub fn check_applied_response_launch(root: &Path) -> crate::Result<()> {
    if let Some((_, plan)) = super::super::service::stored_plan_for_display(root)? {
        check_supervised_resume(root, &plan.id)?;
    }
    Ok(())
}

/// Called before a queued restart, not merely by the UI. Never answers a decision.
pub fn check_supervised_resume(root: &Path, plan_id: &str) -> crate::Result<()> {
    if Store::inspect_registered(root)?.is_none() {
        return Ok(());
    }
    let mut store = Store::open(root)?;
    let plan = store.plan(plan_id)?;
    // Use the observations validated at publication, never an unfenced second read.
    let failed = store.refresh_plan_resumes(&plan, true)?;
    if let Some(item) = failed.first() {
        // The registry owner revalidates and parks unsafe roots before selection.
        // Keep the actionable diagnostic if the entire remaining plan is affected.
        if independent_work(&plan.graph, &registry_for_plan(root, &plan)?, &failed)? {
            return Ok(());
        }
        let message = item
            .reason
            .clone()
            .unwrap_or_else(|| "Retained work is not ready to resume".into());
        if item.status == "waiting_resource" {
            return Err(crate::MaccError::Validation(message));
        }
        if let (Some(id), Some(sha)) = (&item.checkpoint_id, &item.review_sha256) {
            return Err(crate::MaccError::CheckpointWorktreeReview {
                id: id.clone(),
                sha: sha.clone(),
                message,
            });
        }
        return Err(error(message));
    }
    Ok(())
}

fn independent_work(
    graph: &Value,
    registry: &TaskRegistry,
    failed: &[ResponseResume],
) -> crate::Result<bool> {
    // Use the published edges even before the first sync of a revised PRD.
    // In a DAG each independent branch has a first unfinished task whose
    // prerequisites have all been delivered. It can itself need repair.
    let satisfied = crate::coordinator::task_selector::effective_dependency_ids(
        registry,
        registry.external_merged_task_ids.iter(),
    );
    for node in graph::tasks(graph)? {
        let task: crate::coordinator::model::PrdTaskInput =
            serde_json::from_value(node.clone()).map_err(|e| error(e.to_string()))?;
        if !failed.iter().any(|r| r.task_id == task.id)
            && node.get("decision_disposition").is_none()
            && !task
                .gate
                .as_ref()
                .is_some_and(|gate| gate.is_human_approval())
            && !registry.find_task(&task.id).is_some_and(|t| {
                t.manual_review_held() || t.satisfies_dependants() || t.state == "abandoned"
            })
            && task.dependencies.iter().all(|id| satisfied.contains(id))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn tracks_execution(job: &SupervisedResponse) -> bool {
    matches!(job.status.as_str(), "applied" | "no_change")
        && !job.proposal.as_ref().is_some_and(|p| {
            p.action.retains_block() || p.action == SupervisorResponseAction::Clarify
        })
}

impl ResponseResume {
    fn wait_for_resource(&mut self, cause: &crate::MaccError) -> bool {
        let checkout = crate::coordinator::repair_handoff::checkout::temporary(cause)
            || crate::session_store::checkpoints::capture_wait(cause);
        let busy = match cause {
            crate::MaccError::Io { source, .. } => {
                source.kind() == std::io::ErrorKind::TimedOut
                    && source
                        .to_string()
                        .starts_with("MACC_SESSION_AUTHORITY_BUSY:")
            }
            crate::MaccError::Validation(message) => {
                message.starts_with("Session store: MACC_SESSION_AUTHORITY_BUSY:")
                    || message
                        .strip_prefix("Session store: ")
                        .is_some_and(|s| s.starts_with(crate::prd_queue::reporting::RESOURCE_WAIT))
            }
            crate::MaccError::CheckpointSuperseded { current_id, .. } => {
                self.checkpoint_id = Some(current_id.clone());
                true
            }
            _ => false,
        };
        if busy || checkout {
            self.blocks_launch = true;
            self.status = "waiting_resource".into();
            let detail = match cause {
                crate::MaccError::CheckpointSuperseded { current_id, .. } => format!(
                    "Concurrent publication replaced the preview with checkpoint {current_id}."
                ),
                _ => cause.to_string(),
            };
            self.reason = Some(format!("{} Task {} is waiting for checkpoint access. Retry the check without resubmitting the decision. {detail}",
                crate::prd_queue::reporting::RESOURCE_WAIT, self.task_id));
        }
        busy || checkout
    }
}

impl Store {
    fn response_current(&self, plan: &Plan, job: &SupervisedResponse) -> crate::Result<bool> {
        if !job.original.is_owner_question() {
            return Ok(true);
        }
        let p = policy(&self.root)?;
        if job
            .proposal
            .as_ref()
            .is_some_and(|proposal| proposal.patch.is_some())
        {
            return super::checkpoints::owner_publication(self, plan, job, &p);
        }
        Ok(self
            .applicable_owner_answers(plan, &job.original.request.task_id)?
            .iter()
            .any(|answer| answer.id == job.decision_id))
    }

    pub(in crate::coordinator::decisions) fn resume_failures(
        &self,
        plan: &Plan,
    ) -> crate::Result<Vec<ResponseResume>> {
        let mut failures = Vec::new();
        for job in self
            .response_jobs(Some(&plan.id), true)?
            .into_iter()
            .filter(tracks_execution)
        {
            if !self.response_current(plan, &job)? {
                continue;
            }
            for item in job.resume.into_iter().filter(|item| item.blocks_launch) {
                if super::checkpoints::unchanged_since(
                    self,
                    plan,
                    item.graph_version,
                    &item.task_id,
                )? {
                    failures.push(item);
                }
            }
        }
        Ok(failures)
    }

    fn observe_resume(
        &self,
        plan: &Plan,
        recorded: &str,
        registry: &TaskRegistry,
        item: &mut ResponseResume,
        replacement: Option<&recovery::Replacement>,
    ) -> crate::Result<()> {
        let Some(task) = registry.find_task(&item.task_id) else {
            item.status = "waiting_turn".into();
            item.reason = Some(
                "The revised task has not been synchronized into its execution registry".into(),
            );
            return Ok(());
        };
        let policy = policy(&self.root)?;
        for history in self.context_history(&plan.id, &item.task_id)? {
            let context = &history["context"];
            let receipt = &history["receipt"];
            let Some(issued) = receipt["issued_at"]
                .as_str()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            else {
                continue;
            };
            if context["graph_version"].as_u64() != Some(plan.graph_version)
                || !chrono::DateTime::parse_from_rfc3339(recorded).is_ok_and(|at| issued >= at)
                || receipt["context_digest"] != context["context_digest"]
            {
                continue;
            }
            let attempt = context["attempt_id"].as_str().unwrap_or_default();
            let phase = context["phase"].as_str().unwrap_or_default();
            let Ok(fresh) = self.context(plan, &item.task_id, attempt, phase, &policy) else {
                continue;
            };
            if Some(fresh.context_digest.as_str()) != context["context_digest"].as_str() {
                continue;
            }
            let acknowledged = receipt["acknowledged"] == true;
            let started = if receipt["completion_status"] == "issued" {
                execution::started_at(&self.root, task, &fresh, issued)?
            } else {
                None
            };
            if !acknowledged && started.is_none() {
                // Older receipts cannot establish delivery for this new prompt.
                break;
            }
            if item.attempt_id.as_deref() != Some(attempt)
                || item.phase.as_deref() != Some(phase)
                || item.context_digest.as_deref() != Some(&fresh.context_digest)
            {
                item.worker_started_at = None;
                item.acknowledged_at = None;
            }
            item.attempt_id = Some(attempt.into());
            item.phase = Some(phase.into());
            item.context_digest = Some(fresh.context_digest);
            if acknowledged {
                item.status = "context_acknowledged".into();
                item.acknowledged_at.get_or_insert_with(now);
                item.reason = Some("Revised context acknowledged. This receipt does not establish current worker activity or task acceptance.".into());
            } else {
                item.status = "worker_started".into();
                item.worker_started_at = started;
                item.acknowledged_at = None;
                item.reason = Some(
                    "Execution started under the revised context. Acknowledgement is pending."
                        .into(),
                );
            }
            return Ok(());
        }
        // A previous observation may have relied solely on PID existence.
        item.attempt_id = None;
        item.phase = None;
        item.context_digest = None;
        item.worker_started_at = None;
        item.acknowledged_at = None;
        if task.manual_review_held() {
            item.status = "blocked".into();
            item.reason = Some(task.review_instructions());
            // Only this worker is suspended. Independent roots can launch.
            item.blocks_launch = false;
            return Ok(());
        }
        if task.satisfies_dependants() {
            item.status = "not_required".into();
            item.reason = Some("Task already delivered; plan application did not reopen it".into());
            return Ok(());
        }
        if let Err(cause) = self.context(
            plan,
            &item.task_id,
            "resume-preview",
            task.task_runtime.current_phase.as_deref().unwrap_or("dev"),
            &policy,
        ) {
            item.status = "blocked".into();
            item.blocks_launch = true;
            item.reason = Some(cause.to_string());
            return Ok(());
        }
        if task.blocked_on_external.is_some() && task.state == "blocked" {
            item.status = "waiting_external".into();
            item.reason = task.task_runtime.last_error_message.clone();
            return Ok(());
        }
        if task.task_runtime.last_error_code.as_deref() == Some("E905") {
            item.status = "waiting_dependency".into();
            item.reason = task.task_runtime.last_error_message.clone();
            return Ok(());
        }
        let owns_checkpoint = match recovery::has_task_checkpoint(&self.root, &item.task_id) {
            Ok(owns) => owns,
            Err(cause) if item.wait_for_resource(&cause) => return Ok(()),
            Err(cause) => return Err(cause),
        };
        if owns_checkpoint || replacement.is_some() {
            // Recovery resolves only the active plan's worker. Never inspect a same-ID
            // checkpoint from another queued plan as authority for this one.
            let active = read_active_plan(&self.root)?;
            if active.1.id != plan.id {
                item.status = "waiting_turn".into();
                item.reason =
                    Some("Retained checkpoint will be checked when its plan is restored".into());
                return Ok(());
            }
            let preview =
                recovery::preview_decision_context(&self.root, &item.task_id).and_then(|()| {
                    match replacement {
                        Some(retry) => retry.verify(&self.root, task),
                        None => Ok(()),
                    }
                });
            if let Err(cause) = preview {
                if matches!(cause, crate::MaccError::CheckpointSuperseded { .. }) {
                    return Err(cause);
                }
                if item.wait_for_resource(&cause) {
                    return Ok(());
                }
                item.reason = Some(cause.to_string());
                item.blocks_launch = true;
                if let crate::MaccError::CheckpointWorktreeReview { id, sha, .. } = cause {
                    item.status = "needs_review".into();
                    item.checkpoint_id = Some(id);
                    item.review_sha256 = Some(sha);
                } else {
                    item.status = "blocked".into();
                }
                return Ok(());
            }
        }
        item.status = "ready".into();
        item.reason = Some("Resume checks passed; worker has not been observed starting".into());
        Ok(())
    }
}

mod display;
mod execution;
mod refresh;
pub(crate) use display::stop_responses;
pub use display::{ResumeBlocker, ResumeImpact, UnlinkedResume};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn temporary_lookup_contention_is_a_resource_wait_not_a_decision_refusal() {
        let mut item = ResponseResume {
            task_id: "A".into(),
            ..Default::default()
        };
        let busy = crate::session_store::sql::<()>(Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        )))
        .unwrap_err();
        assert!(item.wait_for_resource(&busy));
        assert_eq!(item.status, "waiting_resource");
        assert!(item.blocked());
        assert!(item.blocks_launch);
        assert!(item
            .reason
            .unwrap()
            .contains(crate::prd_queue::reporting::RESOURCE_WAIT));
        let mut item = ResponseResume::default();
        assert!(!item.wait_for_resource(&error("DM_PENDING")));
        assert!(!item.wait_for_resource(&crate::session_store::error(
            "Database and authority project IDs differ"
        )));
        assert_eq!(item, ResponseResume::default());
    }

    #[test]
    fn failures_cover_only_their_dependency_closure() {
        let (_, _, _, mut registry, _) = crate::coordinator::decisions::tests::fixture();
        let item = ResponseResume {
            task_id: "A".into(),
            blocks_launch: true,
            ..Default::default()
        };
        let mut graph = json!({"tasks":[{"id":"A"},{"id":"other","dependencies":["A"]},
            {"id":"grandchild","dependencies":["other"]}]});
        let failed = [item];
        registry.tasks.retain(|t| t.id == "A");
        assert!(!independent_work(&graph, &registry, &failed).unwrap());
        graph["tasks"][1]["dependencies"] = json!([]);
        assert!(independent_work(&graph, &registry, &failed).unwrap());
        registry.tasks[0].state = "todo".into();
        let mut b = registry.tasks[0].clone();
        b.id = "other".into();
        b.state = "blocked".into();
        registry.tasks.push(b);
        assert!(independent_work(&graph, &registry, &failed).unwrap());
        let other = ResponseResume {
            task_id: "other".into(),
            blocks_launch: true,
            ..Default::default()
        };
        assert!(!independent_work(&graph, &registry, &[failed[0].clone(), other]).unwrap());
    }
}
