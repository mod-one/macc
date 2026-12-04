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
    for task in graph::tasks(&plan.graph)? {
        let Some(id) = task["id"].as_str() else {
            continue;
        };
        if project_wide || store.decision_applies(plan, &job.original, id)? {
            result.push(ResponseResume {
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
    store.refresh_supervisor_resumes()
}

/// Shared by CLI/TUI/Web launches, before creating a coordinator subprocess.
pub fn check_applied_response_launch(root: &Path) -> crate::Result<()> {
    let Some(store) = Store::inspect_registered(root)? else {
        return Ok(());
    };
    let config = crate::load_canonical_config(&crate::ProjectPaths::from_root(root).config_path)?;
    let cfg = config.automation.coordinator.as_ref();
    let source = crate::prd_queue::current(root, cfg).path;
    let reference = crate::config::CoordinatorConfigResolved::resolve(cfg).reference_branch;
    for job in store
        .supervisor_responses()?
        .iter()
        .filter(|job| matches!(job.status.as_str(), "applied" | "no_change"))
    {
        let plan = store.plan(&job.plan_id)?;
        if plan.source == source && plan.reference_branch == reference {
            return check_supervised_resume(root, &plan.id);
        }
    }
    Ok(())
}

/// Called before a queued restart, not merely by the UI. Never answers a decision.
pub fn check_supervised_resume(root: &Path, plan_id: &str) -> crate::Result<()> {
    if Store::inspect_registered(root)?.is_none() {
        return Ok(());
    }
    let mut store = Store::open(root)?;
    store.refresh_supervisor_resumes()?;
    for job in store
        .supervisor_responses()?
        .iter()
        .filter(|j| j.plan_id == plan_id && matches!(j.status.as_str(), "applied" | "no_change"))
    {
        if let Some(item) = job.resume.iter().find(|r| r.blocks_launch) {
            let message = item
                .reason
                .clone()
                .unwrap_or_else(|| "Retained work is not ready to resume".into());
            if let (Some(id), Some(sha)) = (&item.checkpoint_id, &item.review_sha256) {
                return Err(crate::MaccError::CheckpointWorktreeReview {
                    id: id.clone(),
                    sha: sha.clone(),
                    message,
                });
            }
            return Err(error(message));
        }
    }
    Ok(())
}

impl Store {
    fn refresh_supervisor_resumes(&mut self) -> crate::Result<()> {
        for mut job in self
            .supervisor_responses()?
            .into_iter()
            .filter(|j| matches!(j.status.as_str(), "applied" | "no_change"))
            .filter(|j| {
                !j.proposal.as_ref().is_some_and(|p| {
                    matches!(
                        p.action,
                        SupervisorResponseAction::KeepBlocked | SupervisorResponseAction::Clarify
                    )
                })
            })
        {
            let observed = encode(&job)?;
            let plan = self.plan(&job.plan_id)?;
            let before = job.resume.clone();
            if job.resume.is_empty() {
                job.resume = targets(self, &plan, &job)?;
            }
            let registry =
                crate::prd_queue::plan_registry::validate_source(&self.root, &plan, false)
                    .and_then(|()| {
                        crate::prd_queue::plan_registry::for_graph(
                            &self.root,
                            &plan,
                            &Default::default(),
                        )
                    });
            for item in &mut job.resume {
                let old = item.clone();
                item.blocks_launch = false;
                item.checkpoint_id = None;
                item.review_sha256 = None;
                if plan.graph_version != item.graph_version {
                    item.status = "superseded".into();
                    item.reason =
                        Some("A newer plan revision requires its own execution receipt".into());
                } else if let Ok(registry) = &registry {
                    self.observe_resume(
                        &plan,
                        job.applied_at.as_deref().unwrap_or(&job.recorded_at),
                        registry,
                        item,
                    )?;
                } else if let Err(cause) = &registry {
                    item.status = "blocked".into();
                    item.blocks_launch = true;
                    item.reason = Some(cause.to_string());
                }
                if *item != old {
                    item.checked_at = Some(now());
                }
            }
            if job.resume != before {
                // Checkpoint inspection may enter native plan reconciliation. Do
                // not hold the decision writer fence while acquiring its locks.
                let _lock = self.mutation_lock()?;
                let unchanged = self
                    .supervisor_responses()?
                    .into_iter()
                    .find(|saved| saved.id == job.id)
                    .map(|saved| encode(&saved))
                    .transpose()?
                    .as_deref()
                    == Some(observed.as_str());
                if unchanged && self.plan(&plan.id)?.graph_version == plan.graph_version {
                    self.save_supervised_response(&job)?;
                }
            }
        }
        Ok(())
    }

    fn observe_resume(
        &self,
        plan: &Plan,
        recorded: &str,
        registry: &TaskRegistry,
        item: &mut ResponseResume,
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
            let after_answer = receipt["issued_at"]
                .as_str()
                .zip(chrono::DateTime::parse_from_rfc3339(recorded).ok())
                .is_some_and(|(issued, recorded)| {
                    chrono::DateTime::parse_from_rfc3339(issued).is_ok_and(|at| at >= recorded)
                });
            if context["graph_version"].as_u64() != Some(item.graph_version)
                || !after_answer
                || receipt["context_digest"] != context["context_digest"]
            {
                continue;
            }
            let attempt = context["attempt_id"].as_str().unwrap_or_default();
            let phase = context["phase"].as_str().unwrap_or_default();
            let fresh = self.context(plan, &item.task_id, attempt, phase, &policy);
            if !fresh.is_ok_and(|fresh| {
                Some(fresh.context_digest.as_str()) == context["context_digest"].as_str()
            }) {
                continue;
            }
            let running = task.task_runtime.claim_id.as_deref() == Some(attempt)
                && task
                    .task_runtime
                    .pid
                    .is_some_and(crate::coordinator::helpers::is_pid_running);
            if running || receipt["acknowledged"] == true {
                if item.attempt_id.as_deref() != Some(attempt) {
                    item.worker_started_at = None;
                    item.acknowledged_at = None;
                }
                item.status = if receipt["acknowledged"] == true {
                    "context_acknowledged"
                } else {
                    "worker_started"
                }
                .into();
                item.attempt_id = Some(attempt.into());
                item.phase = context["phase"].as_str().map(str::to_owned);
                item.context_digest = context["context_digest"].as_str().map(str::to_owned);
                if running {
                    item.worker_started_at = item
                        .worker_started_at
                        .clone()
                        .or_else(|| task.task_runtime.started_at.clone());
                }
                if receipt["acknowledged"] == true && item.acknowledged_at.is_none() {
                    item.acknowledged_at = Some(now());
                }
                item.reason = Some("Execution observed under the revised context; this is not acceptance of the task".into());
                return Ok(());
            }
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
        if recovery::has_task_checkpoint(&self.root, &item.task_id)? {
            // Recovery resolves only the active plan's worker. Never inspect a same-ID
            // checkpoint from another queued plan as authority for this one.
            let active = read_active_plan(&self.root)?;
            if active.1.id != plan.id {
                item.status = "waiting_turn".into();
                item.reason =
                    Some("Retained checkpoint will be checked when its plan is restored".into());
                return Ok(());
            }
            if let Err(cause) = recovery::preview_decision_context(&self.root, &item.task_id) {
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
