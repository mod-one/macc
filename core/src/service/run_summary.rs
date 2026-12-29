use crate::coordinator::model::{Task, TaskRegistry};
use crate::coordinator::wait_attribution::DecisionWaits;
use crate::coordinator::WorkflowState;
use crate::coordinator_storage::{CoordinatorRun, SqliteStorage};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[path = "run_summary_diagnosis.rs"]
mod diagnosis;
pub use diagnosis::{publish_incident, SupervisorAnnotation};

const RECENT_RUN_LIMIT: usize = 5;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorRunHistoryItem {
    pub run_id: String,
    #[serde(default)]
    pub epoch: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor: Option<SupervisorAnnotation>,
    pub status: String,
    pub started_at: String,
    pub stopped_at: Option<String>,
    pub stop_reason: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorRunSummary {
    pub run_id: String,
    #[serde(default)]
    pub epoch: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    /// Independently scoped to the displayed stop, irrespective of live supervisor activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_blocker: Option<crate::coordinator::decisions::ResumeBlocker>,
    /// Same plan and task, but no proof of which run the response addressed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unlinked_responses: Vec<crate::coordinator::decisions::UnlinkedResume>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoped_prd: Option<crate::coordinator::scoped_prd::Incident>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor: Option<SupervisorAnnotation>,
    #[serde(default)]
    pub checkpoint_prelaunch: bool,
    pub status: String,
    pub severity: String,
    pub headline: String,
    pub cause: String,
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_delivery: Option<crate::coordinator::decisions::DiagnosticDelivery>,
    pub error_code: Option<String>,
    pub occurred_at: String,
    pub next_action: String,
    pub dependent_task_ids: Vec<String>,
    pub repeated_count: usize,
    pub recent_runs: Vec<CoordinatorRunHistoryItem>,
    /// Preconditions the root task reported as unsatisfied (E903). Clients
    /// render these as a list under "cannot be implemented because…".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmet_preconditions: Vec<String>,
    /// Paths a precondition names that the root task may not change: the fix
    /// belongs to another module (supervisor repair or another task).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub out_of_scope_paths: Vec<String>,
}

// The store checks claim and decision authority. Consumers of a saved or
// refreshed summary must still reject observations from a different stop.
impl CoordinatorRunSummary {
    fn stopped_task(&self, plan: &str, task: &str) -> bool {
        matches!(
            self.status.as_str(),
            "failed" | "blocked" | "paused" | "crashed"
        ) && !plan.is_empty()
            && !task.is_empty()
            && self.plan_id.as_deref() == Some(plan)
            && self.task_id.as_deref() == Some(task)
    }

    pub fn current_resume_blocker(&self) -> Option<&crate::coordinator::decisions::ResumeBlocker> {
        self.resume_blocker.as_ref().filter(|item| {
            self.stopped_task(&item.plan_id, &item.task_id)
                && !self.run_id.is_empty()
                && self.run_id == item.run_id
                && self.epoch == item.epoch
        })
    }

    pub fn unlinked_for_stop(
        &self,
    ) -> impl Iterator<Item = &crate::coordinator::decisions::UnlinkedResume> {
        self.unlinked_responses
            .iter()
            .filter(|item| self.stopped_task(&item.plan_id, &item.task_id))
    }
}

pub fn load_project_run_summary(
    paths: &crate::ProjectPaths,
    sqlite: &SqliteStorage,
    registry: &TaskRegistry,
) -> Result<Option<CoordinatorRunSummary>> {
    let Some(mut summary) = load_latest_run_summary(sqlite, registry)? else {
        return Ok(None);
    };
    for past in summary.recent_runs.iter_mut().skip(1) {
        past.supervisor = diagnosis::historical_annotation(paths, past);
    }
    if summary.status == "success" {
        if let Some(reason) =
            crate::prd_queue::reporting::stop_after_entry(paths, sqlite, &summary.run_id)?
        {
            return Ok(Some(CoordinatorRunSummary {
                run_id: summary.run_id,
                epoch: summary.epoch,
                occurred_at: summary.occurred_at,
                recent_runs: summary.recent_runs,
                repeated_count: 1,
                status: "blocked".into(),
                severity: "warning".into(),
                headline: "PRD finished; queue transition blocked".into(),
                error_code: Some(crate::prd_queue::transition::CODE.into()),
                cause: reason,
                next_action: "Inspect `macc coordinator prds status`, then use `macc coordinator resume`. No task phase failed.".into(),
                ..Default::default()
            }));
        }
    }
    if !matches!(
        summary.status.as_str(),
        "failed" | "blocked" | "crashed" | "paused"
    ) {
        if matches!(summary.status.as_str(), "running" | "draining") {
            summary.refresh_supervisor(paths);
        }
        return Ok(Some(summary));
    }
    if let Some(task) = summary
        .task_id
        .as_deref()
        .and_then(|id| registry.find_task(id))
    {
        (summary.resume_blocker, summary.unlinked_responses) = crate::coordinator::decisions::stop_responses(
            &paths.root,
            summary.plan_id.as_deref(),
            task,
            &summary.run_id,
            summary.epoch,
        )
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "Cannot verify response scope for the last coordinator stop");
            Default::default()
        });
        refresh_resolved_decision(paths, task, &mut summary)?;
        refresh_provider_error(sqlite, task, &mut summary)?;
        if crate::coordinator::phase_diagnostics::retained_apply_failure(task) {
            summary.headline = format!(
                "{} · Apply preparation blocked before performer launch",
                task.id
            );
            if let Some(cause) = task.task_runtime.last_error.as_ref() {
                summary.cause = cause.clone();
            }
            summary.next_action = "Correct the reported Apply error, then retry the retained dev phase on the same worker.".into();
        } else if let Some(info) = crate::coordinator::scoped_prd::describe(&paths.root, task) {
            summary.headline = "Worker reuse blocked".into();
            summary.cause = info.to_string();
            summary.next_action = match info.cause {
                crate::coordinator::scoped_prd::Cause::LegacyPerformerMarker => "Use native supervisor recovery to archive the historical marker and resume dispatch.".into(),
                crate::coordinator::scoped_prd::Cause::UnverifiedFile => "Inspect the preserved file. Use a free worker or move the file to a safe location before retrying this task.".into(),
            };
            summary.scoped_prd = Some(info);
        }
    }
    summary.refresh_supervisor(paths);
    Ok(Some(summary))
}

/// Old runners truncated the provider error before its message and stored a
/// missing-explanation marker. Only consult the exact failed invocation, and
/// only change the presentation (the task revision must remain authoritative).
fn refresh_provider_error(
    sqlite: &SqliteStorage,
    task: &Task,
    summary: &mut CoordinatorRunSummary,
) -> Result<()> {
    use crate::coordinator::error_normalizer::CanonicalClass;
    use std::ops::ControlFlow;
    let rt = &task.task_runtime;
    if rt.last_error_origin.as_deref() != Some("provider")
        || rt.last_error_code.as_deref() != Some("E901")
        || !summary.cause.starts_with("(no explanation provided:")
        || rt.run_id.as_deref() != Some(summary.run_id.as_str())
        || rt.coordinator_epoch != Some(summary.epoch)
        || rt.claim_id.is_none()
    {
        return Ok(());
    }
    let Some(tool) = task
        .task_tool()
        .or_else(|| rt.extra.get("tool_error")?.get("provider")?.as_str())
    else {
        return Ok(());
    };
    sqlite.scan_events_newest_first(
        crate::coordinator_storage::EventQuery {
            task_id: Some(&task.id),
            event_type: Some("phase_result"),
            skip_heartbeats: false,
        },
        |event| {
            if event.run_id != rt.run_id
                || event.claim_id != rt.claim_id
                || event.coordinator_epoch != rt.coordinator_epoch
                || event.phase != rt.current_phase
            {
                return ControlFlow::Continue(());
            }
            if event.status == "failed" {
                if let Some(raw) = event.payload["provider_output"].as_str() {
                    let inspection = crate::coordinator::runner_output::inspect(tool, 1, raw);
                    if let Some(error) = inspection.error.filter(|e| {
                        matches!(
                            e.canonical_class,
                            CanonicalClass::Auth | CanonicalClass::ModelUnavailable
                        )
                    }) {
                        summary.headline =
                            format!("{} · {} · {}", task.id, tool, error.canonical_class);
                        summary.cause = error.raw_message;
                        summary.error_code = Some(error.error_code);
                        summary.next_action = format!(
                            "Check {tool} access and model, then retry the retained phase for {}.",
                            task.id
                        );
                    }
                }
            }
            ControlFlow::Break(())
        },
    )
}

fn refresh_resolved_decision(
    paths: &crate::ProjectPaths,
    task: &crate::coordinator::model::Task,
    summary: &mut CoordinatorRunSummary,
) -> Result<()> {
    let rt = &task.task_runtime;
    if task.state != "blocked"
        || rt.last_error_code.as_deref() != Some("E903")
        || !matches!(
            rt.last_error_origin.as_deref(),
            Some("decision_context_refresh" | "decisions" | "precondition")
        )
    {
        return Ok(());
    }
    if let Some(reason) = rt
        .extra
        .get("qualification_publication_error")
        .and_then(|v| v.as_str())
    {
        summary.headline = format!("{} · qualification diff could not be prepared", task.id);
        summary.cause = reason.to_owned();
        summary.unmet_preconditions = vec![reason.to_owned()];
        summary.next_action =
            "Review the reported PRD changes, then run macc coordinator resume.".into();
        return Ok(());
    }
    let previous = rt
        .extra
        .get("checkpoint_previous_decision")
        .and_then(|v| v.as_str());
    let Some(id) = crate::coordinator::phase_diagnostics::decision_wait_id(task).or(previous)
    else {
        return Ok(());
    };
    let Some(store) = crate::coordinator::decisions::Store::inspect_registered(&paths.root)? else {
        return Ok(());
    };
    let Some(decision) = store.find_decision(id)? else {
        return Ok(());
    };
    if let Some(message) = decision
        .publication_notice()
        .filter(|_| decision.request.task_id == task.id)
    {
        summary.headline = format!("{} · {}", task.id, message);
        summary.cause = decision
            .publication_error
            .as_ref()
            .unwrap_or(&message)
            .clone();
        summary.unmet_preconditions = vec![summary.cause.clone()];
        summary.next_action = match decision.status.as_str() {
            "resolved" => "Qualification PRD published. Run macc coordinator resume to check the retained phase.".into(),
            _ => format!("Review the qualification diff in the Inbox or run macc decisions show {id}."),
        };
        return Ok(());
    }
    if rt.last_error_origin.as_deref() == Some("precondition") {
        return Ok(());
    }
    if decision.status == "resolved" {
        let reason = if rt.last_error_origin.as_deref() == Some("decision_context_refresh") {
            rt.last_error_message
                .as_deref()
                .unwrap_or("Checkpoint refresh required")
        } else {
            "The retained phase needs a current checkpoint"
        };
        summary.headline = format!(
            "{} · decision resolved · retained phase awaiting resume",
            task.id
        );
        summary.cause = format!("Decision {id} v{} resolved. {reason}", decision.version);
        summary.unmet_preconditions = vec![reason.to_owned()];
        summary.next_action =
            "Run macc coordinator resume to check the retained work and continue.".into();
    }
    Ok(())
}

pub fn load_latest_run_summary(
    sqlite: &SqliteStorage,
    registry: &TaskRegistry,
) -> Result<Option<CoordinatorRunSummary>> {
    let runs = sqlite.get_recent_coordinator_runs(RECENT_RUN_LIMIT)?;
    let Some(latest) = runs.first() else {
        return Ok(None);
    };
    let waits = DecisionWaits::new(registry);
    let reported =
        blocked_root_for_run(registry, latest, &waits).map(|task| waits.reported_task(task));
    let blocked_task = reported.as_deref();
    let dependent_task_ids = blocked_task
        .map(|task| dependent_tasks(registry, &task.id))
        .unwrap_or_default();
    let mut cause = blocked_task.and_then(|task| {
        crate::coordinator::phase_diagnostics::compliance_block(task)
            .map(|b| b.describe())
            .or_else(|| task_error_message(task))
    });
    let checkpoint_prelaunch =
        blocked_task.is_some_and(crate::session_store::checkpoints::recovery::prelaunch_block);
    if let Some(task) = blocked_task.filter(|_| checkpoint_prelaunch) {
        let mut lines = Vec::new();
        if let Some(result) =
            crate::coordinator_storage::retained_performer_result(Some(sqlite), task)?
        {
            lines.push(format!("Performer result: {result}"));
        }
        let rt = &task.task_runtime;
        if let Some(reason) = rt.last_error_message.as_ref().or(rt.last_error.as_ref()) {
            lines.push(format!("Recovery obstacle: {reason}"));
        }
        cause = Some(lines.join("\n"));
    }
    let cause = cause
        .or_else(|| latest.stop_reason.clone())
        .unwrap_or_else(|| default_cause(&latest.status).to_string());
    let error_code = blocked_task
        .and_then(crate::coordinator::phase_diagnostics::effective_code)
        .map(str::to_owned);
    let unmet_preconditions = blocked_task
        .map(|task| {
            crate::coordinator::phase_diagnostics::compliance_block(task)
                .map(|b| vec![b.describe()])
                .unwrap_or_else(|| task.task_runtime.unmet_preconditions.clone())
        })
        .unwrap_or_default();
    let out_of_scope_paths = blocked_task.map(out_of_scope_fix_paths).unwrap_or_default();
    let task_id = blocked_task.map(|task| task.id.clone());
    let severity = severity_for(latest, blocked_task.is_some(), registry);
    let headline = headline_for(latest, blocked_task, dependent_task_ids.len());
    let next_action = blocked_task
        .and_then(|task| {
            crate::coordinator::phase_diagnostics::current_resume_checks(task)
                .iter()
                .find_map(|check| check.next_action(&task.id))
                .or_else(|| waits.next_action(task))
        })
        .unwrap_or_else(|| next_action_for(latest, blocked_task, error_code.as_deref()));
    let signature = outcome_signature(latest);
    let repeated_count = runs
        .iter()
        .filter(|run| outcome_signature(run) == signature)
        .count()
        .max(1);
    let occurred_at = latest
        .stopped_at
        .clone()
        .unwrap_or_else(|| latest.started_at.clone());

    Ok(Some(CoordinatorRunSummary {
        run_id: latest.run_id.clone(),
        epoch: latest.epoch,
        plan_id: blocked_task
            .filter(|t| {
                t.task_runtime.run_id.as_deref() == Some(&latest.run_id)
                    && t.task_runtime.coordinator_epoch == Some(latest.epoch)
            })
            .and_then(|_| {
                registry
                    .extra
                    .get("decision_plan_id")?
                    .as_str()
                    .map(str::to_owned)
            }),
        task_revision: blocked_task
            .map(crate::coordinator::control::task_revision)
            .transpose()?,
        scoped_prd: None,
        checkpoint_prelaunch,
        resume_blocker: None,
        unlinked_responses: Vec::new(),
        supervisor: None,
        status: latest.status.clone(),
        severity: severity.to_string(),
        headline,
        cause,
        task_id,
        phase: blocked_task.and_then(|t| t.task_runtime.current_phase.clone()),
        diagnostic_delivery: blocked_task
            .and_then(|t| t.task_runtime.extra.get("diagnostic_delivery"))
            .and_then(|v| serde_json::from_value(v.clone()).ok()),
        error_code,
        occurred_at,
        next_action,
        dependent_task_ids,
        repeated_count,
        recent_runs: runs
            .into_iter()
            .map(CoordinatorRunHistoryItem::from)
            .collect(),
        unmet_preconditions,
        out_of_scope_paths,
    }))
}

/// Paths recorded by a precondition stop whose fix lies outside the task's
/// change scope.
fn out_of_scope_fix_paths(task: &Task) -> Vec<String> {
    task.task_runtime
        .extra
        .get(crate::coordinator::precondition_scope::OUT_OF_SCOPE_FIX_KEY)
        .and_then(|v| v.get("paths"))
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn blocked_root_for_run<'a>(
    registry: &'a TaskRegistry,
    run: &CoordinatorRun,
    waits: &DecisionWaits<'a>,
) -> Option<&'a Task> {
    if run.status == "stopped_by_user" {
        return None;
    }
    let terminal = matches!(run.status.as_str(), "blocked" | "failed" | "crashed");
    registry
        .tasks
        .iter()
        .filter(|task| {
            task.workflow_state() == Some(WorkflowState::Blocked)
                || terminal && waits.is_owner(task)
        })
        .filter(|task| terminal || task.task_runtime.run_id.as_deref() == Some(&run.run_id))
        .min_by_key(|task| {
            (
                waits.is_consumer(task)
                    || task.task_runtime.last_error_code.as_deref() == Some("E905"),
                task.task_runtime.run_id.as_deref() != Some(&run.run_id),
            )
        })
}

fn task_error_message(task: &Task) -> Option<String> {
    if crate::coordinator::phase_diagnostics::effective_code(task) == Some("E903")
        && !task.task_runtime.unmet_preconditions.is_empty()
        && task
            .task_runtime
            .last_error_origin
            .as_deref()
            .is_none_or(|origin| origin == "precondition" || origin == "runner")
    {
        return Some(
            crate::coordinator::engine::transitions::describe_unmet_preconditions(
                &task.id,
                &task.task_runtime.unmet_preconditions,
                task.task_runtime.result_explanation.as_deref(),
            ),
        );
    }
    task.task_runtime
        .last_error_message
        .clone()
        .or_else(|| task.task_runtime.last_error.clone())
        .filter(|message| !message.trim().is_empty())
}

fn dependent_tasks(registry: &TaskRegistry, root_id: &str) -> Vec<String> {
    let tasks: HashMap<&str, &Task> = registry
        .tasks
        .iter()
        .map(|task| (task.id.as_str(), task))
        .collect();
    let mut dependents = registry
        .tasks
        .iter()
        .filter(|task| !task.is_merged() && task.id != root_id)
        .filter(|task| reaches_dependency(task, root_id, &tasks, &mut HashSet::new()))
        .map(|task| task.id.clone())
        .collect::<Vec<_>>();
    dependents.sort();
    dependents
}

fn reaches_dependency(
    task: &Task,
    target: &str,
    tasks: &HashMap<&str, &Task>,
    visiting: &mut HashSet<String>,
) -> bool {
    if !visiting.insert(task.id.clone()) {
        return false;
    }
    for dependency in task.dependency_ids() {
        if dependency == target {
            return true;
        }
        if let Some(dependency_task) = tasks.get(dependency.as_str()) {
            if reaches_dependency(dependency_task, target, tasks, visiting) {
                return true;
            }
        }
    }
    visiting.remove(&task.id);
    false
}

fn severity_for(
    run: &CoordinatorRun,
    has_blocked_root: bool,
    registry: &TaskRegistry,
) -> &'static str {
    match run.status.as_str() {
        "running" | "draining" => "info",
        "blocked" | "failed" | "crashed" => "error",
        "paused" | "stopped_by_user" | "force_stopping" => "warning",
        "success"
            if has_blocked_root
                || registry
                    .tasks
                    .iter()
                    .any(|task| task.workflow_state() == Some(WorkflowState::Blocked)) =>
        {
            "warning"
        }
        "success" => "success",
        _ if has_blocked_root => "error",
        _ => "warning",
    }
}

fn headline_for(run: &CoordinatorRun, blocked: Option<&Task>, dependent_count: usize) -> String {
    if let Some(task) = blocked {
        if crate::session_store::checkpoints::recovery::prelaunch_block(task) {
            if task
                .task_runtime
                .last_error_message
                .as_deref()
                .is_some_and(|s| s.contains("MACC_SESSION_AUTHORITY_BUSY"))
            {
                return format!(
                    "{} · session store busy before provider launch. Worker retained.",
                    task.id
                );
            }
            return task
                .retained_attempt_summary()
                .unwrap_or_else(|| format!("{} · retained worker recovery required", task.id));
        }
        if crate::coordinator::phase_diagnostics::compliance_block(task).is_some() {
            return format!("Independent review blocked {} on a governed decision; {} remaining task(s) depend on it.", task.id, dependent_count);
        }
        if crate::coordinator::phase_diagnostics::checkpoint_drift(task) {
            return format!(
                "{} paused before {} launch because its checkpoint context changed.",
                task.id,
                task.task_runtime
                    .current_phase
                    .as_deref()
                    .unwrap_or("worker")
            );
        }
        if crate::coordinator::phase_diagnostics::context_refresh_blocked(task) {
            return format!(
                "{} needs a native context refresh; retained work is preserved.",
                task.id
            );
        }
        if task.task_runtime.extra.contains_key("diagnostic_delivery") {
            return format!("Diagnostic report complete for {}; external verification pending; feature acceptance withheld.",task.id);
        }

        let code =
            crate::coordinator::phase_diagnostics::effective_code(task).unwrap_or("unknown error");
        if code == "E903" || !task.task_runtime.unmet_preconditions.is_empty() {
            // Runs recorded before the structured list existed carry no
            // items: say "a precondition" rather than inventing a count.
            let count = task.task_runtime.unmet_preconditions.len();
            let what = match count {
                0 => "a precondition is not satisfied".to_string(),
                1 => "1 precondition is not satisfied".to_string(),
                n => format!("{n} preconditions are not satisfied"),
            };
            return format!(
                "{} cannot be implemented yet: {}; {} remaining task(s) depend on it.",
                task.id, what, dependent_count
            );
        }
        return format!(
            "Cannot continue: {} is blocked ({}) and {} remaining task(s) depend on it.",
            task.id, code, dependent_count
        );
    }
    match run.status.as_str() {
        "running" | "draining" => "Coordinator run is active.".to_string(),
        "success" => "Coordinator completed successfully.".to_string(),
        "paused" => "Coordinator paused and is waiting for user action.".to_string(),
        "stopped_by_user" | "force_stopping" => "Coordinator was stopped by the user.".to_string(),
        "crashed" => "Coordinator process crashed unexpectedly.".to_string(),
        "failed" => "Coordinator stopped after an execution failure.".to_string(),
        "blocked" => "Coordinator cannot continue because work is blocked.".to_string(),
        status => format!("Coordinator stopped with status '{}'.", status),
    }
}

fn next_action_for(run: &CoordinatorRun, blocked: Option<&Task>, code: Option<&str>) -> String {
    if let Some(task) = blocked {
        if crate::coordinator::phase_diagnostics::checkpoint_drift(task) {
            return format!("Inspect the changed fields in the checkpoint diagnostic for {}. Resume the retained phase with `macc coordinator resume` after reconciliation.",task.id);
        }
        if crate::session_store::checkpoints::recovery::prelaunch_block(task) {
            return format!(
                "Run `macc coordinator resume` to reconcile the retained attempt for {}.",
                task.id
            );
        }
        if crate::coordinator::phase_diagnostics::context_refresh_blocked(task) {
            return format!("Run `macc coordinator resume` to refresh the retained {} context for {}. Review worktree changes when prompted.",task.task_runtime.current_phase.as_deref().unwrap_or("execution"),task.id);
        }
        if task.task_runtime.extra.contains_key("diagnostic_delivery") {
            return "Open Decisions: independently verify the selected assistance, or explicitly reconcile that selection. Then retry the retained review. An unchanged restart or a diagnostic report cannot supply external evidence or authorize release.".into();
        }

        let out_of_scope = out_of_scope_fix_paths(task);
        if !out_of_scope.is_empty() {
            return format!(
                "The fix lies outside {}'s change scope ({}): let the supervisor repair it (`macc supervisor start`, or run with `--supervisor`), or add a PRD task that owns those paths; then run `macc coordinator unblock-task --task {} --evidence \"<commit>\"`.",
                task.id,
                out_of_scope.join(", "),
                task.id
            );
        }
        if let Some(block) = crate::coordinator::phase_diagnostics::compliance_block(task) {
            return block.next_action();
        }
        if task.task_runtime.last_error_origin.as_deref() == Some("decisions") {
            return format!("Open Decisions for {}: inspect the exact decision named in the cause, its selected response and failed independent check. Supply evidence, or propose an explicit governed revision/deferral. Then retry the retained phase; a generic unblock or unchanged restart cannot establish compliance.",task.id);
        }
        if code == Some("E903") || !task.task_runtime.unmet_preconditions.is_empty() {
            return format!(
                "Satisfy the recorded precondition(s) (this is not a tool failure; retrying unchanged will stop again), then run `macc coordinator unblock-task --task {} --evidence \"<evidence>\"`.",
                task.id
            );
        }
        if matches!(code, Some("E201" | "E203"))
            && task.task_runtime.last_error_origin.as_deref() == Some("provider")
        {
            return format!(
                "Check tool access and model, then retry the retained phase for {}.",
                task.id
            );
        }
        if matches!(code, Some("E904" | "E906" | "E907")) {
            return format!(
                "Resolve the recorded condition, then run `macc coordinator unblock-task --task {} --evidence \"<evidence>\"`.",
                task.id
            );
        }
        if code == Some("E905") {
            return "Resolve the blocked root task named in the dependency chain; dependants will unblock automatically.".to_string();
        }
        return format!(
            "Resolve {} ({}) or explicitly abandon it, then start a new coordinator run.",
            task.id,
            code.unwrap_or("unknown error")
        );
    }
    match run.status.as_str() {
        "running" | "draining" => "Monitor the active tasks and logs.".to_string(),
        "success" => "No action required.".to_string(),
        "paused" => "Resolve the recorded pause cause, then resume the coordinator.".to_string(),
        "stopped_by_user" | "force_stopping" => {
            "Review remaining tasks, then start the coordinator when ready.".to_string()
        }
        "crashed" => {
            "Inspect the run cause and logs before restarting the coordinator.".to_string()
        }
        _ => "Fix the recorded cause before starting another coordinator run.".to_string(),
    }
}

fn default_cause(status: &str) -> &'static str {
    match status {
        "success" => "All coordinator work completed.",
        "paused" => "The coordinator is paused and waiting for user action.",
        "stopped_by_user" | "force_stopping" => "The run was stopped by an operator.",
        "running" | "draining" => "The run is still active.",
        _ => "No detailed cause was recorded for this run.",
    }
}

fn outcome_signature(run: &CoordinatorRun) -> String {
    let status = match run.status.as_str() {
        "blocked" | "failed" | "crashed" => "unsuccessful",
        other => other,
    };
    let reason = run
        .stop_reason
        .as_deref()
        .unwrap_or_default()
        .trim()
        .replace("Err(Validation(\"", "")
        .replace("Validation error: ", "")
        .replace("\\n", "\n")
        .trim_end_matches("\"))")
        .trim()
        .to_string();
    format!("{status}:{reason}")
}

impl From<CoordinatorRun> for CoordinatorRunHistoryItem {
    fn from(run: CoordinatorRun) -> Self {
        Self {
            run_id: run.run_id,
            epoch: run.epoch,
            supervisor: None,
            status: run.status,
            started_at: run.started_at,
            stopped_at: run.stopped_at,
            stop_reason: run.stop_reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::load_latest_run_summary;
    use crate::coordinator::model::TaskRegistry;
    use crate::coordinator_storage::{CoordinatorRun, CoordinatorStoragePaths, SqliteStorage};
    use crate::ProjectPaths;
    use serde_json::json;

    fn run(run_id: &str, started_at: &str, status: &str, reason: &str) -> CoordinatorRun {
        CoordinatorRun {
            run_id: run_id.to_string(),
            pid: 1,
            hostname: "test".to_string(),
            started_at: started_at.to_string(),
            last_tick_at: None,
            stopped_at: Some(started_at.to_string()),
            status: status.to_string(),
            epoch: 1,
            version: "test".to_string(),
            stop_reason: Some(reason.to_string()),
        }
    }

    #[test]
    fn legacy_queue_handoff_stop_is_scoped_and_preserves_successful_entry_history() {
        use crate::prd_queue::{self, Entry, Progress};
        let root = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(root.path());
        let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let registry = TaskRegistry::default();
        let stop =
            "Cannot replace registry with cloud.json: unfinished work outside this PRD: WINDOWS";
        let mut progress = Progress {
            entries: ["ui.json", "cloud.json"]
                .map(|p| Entry {
                    path: p.into(),
                    fingerprint: "pin".into(),
                    task_ids: vec![],
                })
                .to_vec(),
            next: 1,
            status: "blocked".into(),
            reason: Some(stop.into()),
            ..Default::default()
        };
        prd_queue::save(root.path(), &progress).unwrap();
        assert_eq!(progress.idle_health(), "blocked");
        db.upsert_coordinator_run(&run(
            "queue-123-0",
            "2026-12-05T02:10:00Z",
            "success",
            "entry complete",
        ))
        .unwrap();
        let summary = || {
            super::load_project_run_summary(&paths, &db, &registry)
                .unwrap()
                .unwrap()
        };
        for (seq, run_id, message, blocked) in [
            (1, "queue-older-0", "PRD 1/2: ui.json", false),
            (2, "queue-123-0", "PRD 1/2: other.json", false),
            (3, "queue-123-0", "PRD 1/2: ui.json", true),
        ] {
            db.append_event(&json!({"event_id":format!("queue-{seq}"),"type":"prd_queue_completed_entry","seq":seq,"run_id":run_id,
                "ts":"2026-12-05T02:10:00Z","source":"coordinator:native","task_id":"-","phase":"run","status":"success","payload":{"message":message}})).unwrap();
            let current = summary();
            assert_eq!(current.status, if blocked { "blocked" } else { "success" });
            if blocked {
                assert_eq!(current.cause, stop);
                assert!(current.task_id.is_none());
                assert_eq!(
                    current.error_code.as_deref(),
                    Some(prd_queue::transition::CODE)
                );
                assert_eq!(current.recent_runs[0].status, "success");
                assert_eq!(
                    prd_queue::reporting::managed_handoff_failure(&paths, "2026-12-05T01:00:00Z")
                        .unwrap()
                        .as_deref(),
                    Some(stop)
                );
                assert!(prd_queue::reporting::managed_handoff_failure(
                    &paths,
                    "2026-12-05T03:00:00Z"
                )
                .unwrap()
                .is_none());
            }
        }
        progress.status = "running".into();
        prd_queue::save(root.path(), &progress).unwrap();
        assert_eq!(summary().status, "success");
        assert_eq!(progress.idle_health(), "waiting");
        progress.status = "completed".into();
        progress.next = progress.entries.len();
        assert_eq!(progress.idle_health(), "completed");
    }

    #[test]
    fn compliance_summary_preserves_finding_versions_and_governed_next_action() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(root.path());
        let sqlite = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        sqlite
            .upsert_coordinator_run(&run(
                "review",
                "2026-11-17T08:00:00Z",
                "blocked",
                "DM_COMPLIANCE",
            ))
            .unwrap();
        let pin = json!({"plan_id":"plan","attempt_id":"attempt","phase":"review","digest":"sha256:context"});
        let block = json!({"task_id":"A","plan_id":"plan","attempt_id":"attempt","context_digest":"sha256:context","findings":[{"decision_id":"choice","decision_kind":"decision","version":3,"status":"needs_human_review","evidence":"src/issuer.rs:26-41 violates the normative transaction invariant","resolution_origin":"delegated_autonomous"}]});
        let registry=TaskRegistry::from_value(&json!({"tasks":[{"id":"A","state":"blocked","task_runtime":{"run_id":"review","current_phase":"review","last_error_code":"E903","last_error_origin":"decisions","last_error_message":"DM_COMPLIANCE: generic old fragment","decision_context":pin,"review_compliance_block":block}}]})).unwrap();
        let summary = load_latest_run_summary(&sqlite, &registry)
            .unwrap()
            .unwrap();
        assert!(
            summary.cause.contains("choice v3") && summary.cause.contains("src/issuer.rs:26-41")
        );
        assert!(summary.headline.contains("Independent review blocked"));
        assert!(
            summary.next_action.contains("choice v3")
                && summary.next_action.contains("governed revision")
        );
        assert!(!summary.next_action.contains("unblock-task"));
        assert_eq!(summary.unmet_preconditions, vec![summary.cause.clone()]);
    }

    #[test]
    fn stale_fix_summary_does_not_ask_for_human_evidence_or_an_internal_question() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(root.path());
        let sqlite = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        sqlite
            .upsert_coordinator_run(&run(
                "stale",
                "2026-11-15T01:48:00Z",
                "blocked",
                "E903: DM_STALE: context changed",
            ))
            .unwrap();
        let registry=TaskRegistry::from_value(&json!({"tasks":[{"id":"VERIFY","state":"blocked","task_runtime":{"current_phase":"fix","last_error_code":"E903","last_error_origin":"decisions","last_error_message":"DM_STALE: context changed","decision_wait":"context_refresh"}}]})).unwrap();
        let summary = load_latest_run_summary(&sqlite, &registry)
            .unwrap()
            .unwrap();
        assert!(summary.headline.contains("context refresh"));
        assert!(summary.next_action.contains("retained fix context"));
        assert!(!summary.next_action.contains("Open Decisions"));
        assert!(!summary.next_action.contains("Supply evidence"));
    }

    #[test]
    fn blocked_summary_leads_with_root_cause_dependents_and_repetition() {
        let root = tempfile::tempdir().expect("temp project");
        let paths = ProjectPaths::from_root(root.path());
        let sqlite = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let reason = "Coordinator made no progress for 5 cycles";
        sqlite
            .upsert_coordinator_run(&run("run-1", "2026-08-29T16:28:00Z", "crashed", reason))
            .expect("first run");
        sqlite
            .upsert_coordinator_run(&run("run-2", "2026-08-29T18:00:00Z", "crashed", reason))
            .expect("second run");
        let registry = TaskRegistry::from_value(&json!({
            "tasks": [
                {
                    "id": "L4K-ROLLOUT-001",
                    "state": "blocked",
                    "task_runtime": {
                        "run_id": "run-2",
                        "last_error_code": "E902",
                        "last_error_message": "V-001 accessibility parity is unresolved"
                    }
                },
                {"id":"L4K-ROLLOUT-ACCEPTANCE-001","state":"todo","dependencies":["L4K-ROLLOUT-001"]},
                {"id":"L4K-REACTFLOW-CLEANUP-001","state":"todo","dependencies":["L4K-ROLLOUT-ACCEPTANCE-001"]},
                {"id":"L4K-VERIFY-002","state":"todo","dependencies":["L4K-REACTFLOW-CLEANUP-001"]}
            ]
        }))
        .expect("registry");

        let summary = load_latest_run_summary(&sqlite, &registry)
            .expect("summary")
            .expect("latest run");

        assert_eq!(summary.severity, "error");
        assert_eq!(summary.task_id.as_deref(), Some("L4K-ROLLOUT-001"));
        assert_eq!(summary.error_code.as_deref(), Some("E902"));
        assert!(summary.cause.contains("V-001"));
        assert_eq!(summary.dependent_task_ids.len(), 3);
        assert_eq!(summary.repeated_count, 2);
        assert!(!summary.next_action.contains("unlock"));
        assert!(summary.next_action.contains("L4K-ROLLOUT-001"));
    }

    #[test]
    fn precondition_stop_is_summarised_as_cannot_be_implemented_with_the_list() {
        let root = tempfile::tempdir().expect("temp project");
        let paths = ProjectPaths::from_root(root.path());
        let sqlite = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        sqlite
            .upsert_coordinator_run(&run("run-1", "2026-09-21T09:48:00Z", "blocked", "blocked"))
            .expect("run");
        let registry = TaskRegistry::from_value(&json!({
            "tasks": [
                {
                    "id": "SEC-API-003",
                    "state": "blocked",
                    "task_runtime": {
                        "run_id": "run-1",
                        "last_error_code": "E903",
                        "last_error_message": "Task SEC-API-003 cannot be implemented because the following preconditions are not satisfied:\n  - SEC-CR-001 approval pending\n  - recovery-code entity undecided",
                        "unmet_preconditions": ["SEC-CR-001 approval pending", "recovery-code entity undecided"]
                    }
                },
                {"id":"SEC-API-004","state":"blocked","dependencies":["SEC-API-003"],
                 "task_runtime":{"last_error_code":"E905"}}
            ]
        }))
        .expect("registry");

        let summary = load_latest_run_summary(&sqlite, &registry)
            .expect("summary")
            .expect("latest run");

        assert_eq!(summary.task_id.as_deref(), Some("SEC-API-003"));
        assert_eq!(summary.error_code.as_deref(), Some("E903"));
        assert_eq!(summary.unmet_preconditions.len(), 2);
        assert!(
            summary.headline.contains("cannot be implemented yet")
                && summary
                    .headline
                    .contains("2 preconditions are not satisfied"),
            "{}",
            summary.headline
        );
        assert!(summary.cause.contains("- SEC-CR-001 approval pending"));
        assert!(summary
            .next_action
            .contains("unblock-task --task SEC-API-003"));
        assert!(summary.next_action.contains("not a tool failure"));
        assert_eq!(summary.dependent_task_ids, vec!["SEC-API-004".to_string()]);
    }

    #[test]
    fn an_out_of_scope_precondition_points_to_a_repair_not_a_retry() {
        let root = tempfile::tempdir().expect("temp project");
        let paths = ProjectPaths::from_root(root.path());
        let sqlite = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        sqlite
            .upsert_coordinator_run(&run("run-1", "2026-09-21T09:48:00Z", "blocked", "blocked"))
            .expect("run");
        let registry = TaskRegistry::from_value(&json!({
            "tasks": [{
                "id": "WEB-UI-005",
                "state": "blocked",
                "task_runtime": {
                    "run_id": "run-1",
                    "last_error_code": "E903",
                    "unmet_preconditions": ["apps/api/src/routes/session.ts must expose the web audience"],
                    "out_of_scope_fix": {"paths": ["apps/api/src/routes/session.ts"]}
                }
            }]
        }))
        .expect("registry");
        let summary = load_latest_run_summary(&sqlite, &registry)
            .expect("summary")
            .expect("latest run");
        assert_eq!(
            summary.out_of_scope_paths,
            vec!["apps/api/src/routes/session.ts".to_string()]
        );
        assert!(summary
            .next_action
            .contains("outside WEB-UI-005's change scope"));
        assert!(summary.next_action.contains("macc supervisor start"));
    }

    #[test]
    fn successful_run_is_a_positive_result_with_no_recovery_action() {
        let root = tempfile::tempdir().expect("temp project");
        let paths = ProjectPaths::from_root(root.path());
        let sqlite = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        sqlite
            .upsert_coordinator_run(&run(
                "run-ok",
                "2026-08-30T09:00:00Z",
                "success",
                "all tasks completed",
            ))
            .expect("successful run");

        let summary = load_latest_run_summary(&sqlite, &TaskRegistry::default())
            .expect("summary")
            .expect("latest run");
        assert_eq!(summary.severity, "success");
        assert_eq!(summary.next_action, "No action required.");
    }

    #[test]
    fn successful_run_is_not_hijacked_by_an_old_blocked_task() {
        let root = tempfile::tempdir().expect("temp project");
        let paths = ProjectPaths::from_root(root.path());
        let sqlite = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        sqlite
            .upsert_coordinator_run(&run(
                "run-ok",
                "2026-08-30T09:00:00Z",
                "success",
                "all tasks completed",
            ))
            .expect("successful run");
        let registry = TaskRegistry::from_value(&json!({
            "tasks": [{
                "id": "OLD-BLOCKER",
                "state": "blocked",
                "task_runtime": {
                    "run_id": "old-run",
                    "last_error_code": "E902",
                    "last_error_message": "old failure"
                }
            }]
        }))
        .expect("registry");

        let summary = load_latest_run_summary(&sqlite, &registry)
            .expect("summary")
            .expect("latest run");
        assert_eq!(summary.headline, "Coordinator completed successfully.");
        assert_eq!(summary.task_id, None);
    }

    #[test]
    fn operator_drain_is_not_attributed_to_a_failed_task_in_the_same_run() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(root.path());
        let sqlite = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let reason = "Drain complete. Active work has finished.";
        sqlite
            .upsert_coordinator_run(&run(
                "current",
                "2026-11-26T20:42:09Z",
                "stopped_by_user",
                reason,
            ))
            .unwrap();
        let registry = TaskRegistry::from_value(&json!({"tasks": [{
            "id": "PERMS", "state": "blocked",
            "task_runtime": {"run_id": "current", "last_error_message": "tool execution failed"}
        }]}))
        .unwrap();
        let summary = load_latest_run_summary(&sqlite, &registry)
            .unwrap()
            .unwrap();
        assert_eq!(summary.cause, reason);
        assert_eq!(summary.task_id, None);
        assert_eq!(summary.headline, "Coordinator was stopped by the user.");
    }

    #[test]
    fn paused_run_is_not_reported_as_successful() {
        let root = tempfile::tempdir().expect("temp project");
        let paths = ProjectPaths::from_root(root.path());
        let sqlite = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        sqlite
            .upsert_coordinator_run(&run(
                "run-paused",
                "2026-08-30T09:00:00Z",
                "paused",
                "review requires operator approval",
            ))
            .expect("paused run");

        let summary = load_latest_run_summary(&sqlite, &TaskRegistry::default())
            .expect("summary")
            .expect("latest run");
        assert_eq!(summary.severity, "warning");
        assert!(summary.headline.contains("paused"));
        assert!(summary.next_action.contains("resume"));
    }
}
