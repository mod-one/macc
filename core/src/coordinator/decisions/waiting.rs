//! Native unresolved prerequisites; a wait is not a provider failure.
use super::*;
use serde::{Deserialize, Serialize};
use std::path::Path;
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingDecision {
    pub id: String,
    pub version: u64,
    pub status: String,
    pub task_id: String,
    pub question: String,
    #[serde(default)]
    pub owner_task_id: String,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub inaccessible_reason: Option<String>,
}
pub fn pending_for_task(root: &Path, task: &str) -> crate::Result<Option<PendingDecision>> {
    find_pending(root, task, false)
}

pub(crate) fn pending_owned_intervention(
    root: &Path,
    task: &str,
) -> crate::Result<Option<PendingDecision>> {
    find_pending(root, task, true)
}

fn find_pending(
    root: &Path,
    task: &str,
    owned_intervention_only: bool,
) -> crate::Result<Option<PendingDecision>> {
    if !policy(root)?.enabled {
        return Ok(None);
    }
    let (store, plan) = active_plan(root)?;
    find_pending_in_plan(&store, &plan, task, owned_intervention_only)
}

pub(crate) fn check_unblock_owner(
    root: &Path,
    task: &crate::coordinator::model::Task,
) -> crate::Result<()> {
    if !policy(root)?.enabled {
        return Ok(());
    }
    let Some(store) = Store::inspect_registered(root)? else {
        return Ok(());
    };
    let cfg = crate::load_canonical_config(&crate::ProjectPaths::from_root(root).config_path)?;
    let cfg = cfg.automation.coordinator.as_ref();
    let reference = crate::config::CoordinatorConfigResolved::resolve(cfg).reference_branch;
    let bound = task
        .task_runtime
        .extra
        .get("decision_context")
        .and_then(|ctx| ctx["plan_id"].as_str());
    let plans = store.plans()?;
    let owners: Vec<_> = plans
        .iter()
        .filter(|p| {
            p.reference_branch == reference
                && bound.is_none_or(|id| id == p.id)
                && p.graph["tasks"]
                    .as_array()
                    .is_some_and(|ts| ts.iter().any(|t| t["id"] == task.id))
        })
        .collect();
    let [plan] = owners.as_slice() else {
        return Err(error(format!("Cannot identify a unique decision plan for task {}. Matching PRDs: {:?}. Run `macc coordinator resume`.",task.id,owners.iter().map(|p| &p.source).collect::<Vec<_>>())));
    };
    if let Some(wait) = find_pending_in_plan(&store, plan, &task.id, false)? {
        return Err(error(format!("{} in {}. {}. Run `macc coordinator resume` to reconcile progress and inspect the outstanding decision.",task.id,plan.source,wait.reason())));
    }
    if crate::prd_queue::current(root, cfg).path != plan.source {
        return Err(error(format!(
            "Task {} belongs to {}. Run `macc coordinator resume` to restore the queue position.",
            task.id, plan.source
        )));
    }
    Ok(())
}

fn find_pending_in_plan(
    store: &Store,
    plan: &Plan,
    task: &str,
    owned_intervention_only: bool,
) -> crate::Result<Option<PendingDecision>> {
    for d in store.applicable_decisions(plan)? {
        if owned_intervention_only
            && (d.request.task_id != task
                || !matches!(d.status.as_str(), "blocked_external" | "pending_human")
                || d.request.intervention.is_none())
        {
            continue;
        }
        if matches!(
            d.status.as_str(),
            "pending_human"
                | "awaiting_supervisor"
                | "awaiting_publication"
                | "blocked_external"
                | "conditional"
                | "expired"
                | "rejected"
                | "conflict"
                | "waiting_dependency"
                | "investigating"
        ) && store.decision_applies(plan, &d, task)?
            && !store.project_instruction_reconciled_for_plan(&d, plan)?
        {
            return Ok(Some(PendingDecision::for_task(&d, task)));
        }
    }
    Ok(None)
}
/// A propagated gate must not replace a consumer's independent failure.
pub(super) fn independent_consumer_failure(
    task: &crate::coordinator::model::Task,
    owner: &str,
) -> bool {
    if task.state != "blocked" || task.id == owner {
        return false;
    }
    match task.task_runtime.last_error_code.as_deref() {
        None | Some("E905") => false,
        Some("E903") => {
            task.task_runtime.last_error_origin.as_deref() == Some("precondition")
                || crate::coordinator::phase_diagnostics::decision_integrity_block(task)
        }
        Some(_) => true,
    }
}
const CAPTURE_SINCE: &str = "checkpoint_capture_wait_since";
const CAPTURE_WINDOW_SECONDS: i64 = 300;

/// Keep the historical decision link but publish the current recovery failure in every projection.
pub(crate) fn record_refresh_failure(
    task: &mut crate::coordinator::model::Task,
    error: &crate::MaccError,
) {
    // The confirmation digest includes the task record. Persisting the digest
    // in that same record would invalidate every preview as soon as it was shown.
    let cause = match error {
        crate::MaccError::CheckpointWorktreeReview { message, .. } => message.clone(),
        other => other.to_string(),
    };
    let capturing = crate::session_store::checkpoints::capture_wait(error);
    let reason = if capturing {
        cause
    } else {
        format!("DM_STALE: native context reconciliation blocked: {cause}")
    };
    let runtime = &mut task.task_runtime;
    let since = runtime
        .extra
        .get(CAPTURE_SINCE)
        .and_then(serde_json::Value::as_i64);
    let previous = runtime
        .extra
        .get("decision_wait")
        .filter(|id| id.as_str().is_some_and(|id| id != "context_refresh"))
        .or_else(|| runtime.extra.get("checkpoint_previous_decision"))
        .cloned();
    clear_wait_binding(runtime);
    if let Some(id) = previous {
        runtime
            .extra
            .insert("checkpoint_previous_decision".into(), id);
    }
    runtime
        .extra
        .insert("decision_wait".into(), "context_refresh".into());
    if capturing {
        // The idle engine already schedules a sync for native refreshes. Bound
        // that keepalive independently of the stage's content-failure budget.
        // An expired wait is still eligible on the next explicit sync.
        let now = chrono::Utc::now().timestamp();
        let since = since.unwrap_or(now).min(now);
        runtime.extra.insert(CAPTURE_SINCE.into(), since.into());
        if now.saturating_sub(since) < CAPTURE_WINDOW_SECONDS {
            runtime
                .extra
                .insert("native_context_refresh".into(), true.into());
        }
    }
    runtime.result_explanation = None;
    runtime.last_error = Some(reason.clone());
    runtime.unmet_preconditions = vec![reason.clone()];
    if runtime.current_phase.as_deref() == Some("review") {
        runtime.extra.insert("review_refresh_cause".into(),serde_json::json!({"cause":reason,"attempt":runtime.extra.get("decision_context").map(|v|&v["attempt_id"])}));
    }
    runtime.set_last_error_details("E903", "decision_context_refresh", reason);
}

pub(super) fn clear_wait_binding(runtime: &mut crate::coordinator::model::TaskRuntime) {
    for key in [
        "decision_wait",
        "decision_wait_status",
        "checkpoint_previous_decision",
        "decision_wait_owner",
        "decision_wait_action",
        "decision_wait_reason",
        "native_context_refresh",
        CAPTURE_SINCE,
    ] {
        runtime.extra.remove(key);
    }
}

impl PendingDecision {
    pub(super) fn for_task(decision: &Decision, task: &str) -> Self {
        let review = decision.status == "pending_human"
            && decision.requires_human_renewal
            && !decision.publications.is_empty();
        Self {
            id: decision.id.clone(),
            version: decision.version,
            status: if review {
                "publication_review".into()
            } else {
                decision.status.clone()
            },
            task_id: task.into(),
            owner_task_id: decision.request.task_id.clone(),
            question: decision
                .publication_notice()
                .unwrap_or_else(|| decision.request.question.clone()),
            action: decision
                .request
                .intervention
                .as_ref()
                .map(|v| v.action.clone()),
            inaccessible_reason: decision
                .request
                .intervention
                .as_ref()
                .map(|v| v.inaccessible_reason.clone()),
        }
    }
    pub fn reason(&self) -> String {
        if matches!(
            self.status.as_str(),
            "awaiting_publication" | "publication_review"
        ) {
            return format!(
                "{}. Inspect the exact change with macc decisions show {}.",
                self.question, self.id
            );
        }
        if self.status == "awaiting_supervisor" {
            return format!("DM_PENDING: Response recorded for decision {}. Waiting for supervisor reconciliation; start the supervisor if it is stopped. No verification or plan change has been applied", self.id);
        }
        if self.status == "blocked_external" {
            return format!("DM_PENDING: blocked: external intervention required; decision {}: {}. Action: {}. Unavailable: {}. Retained work is preserved", self.id, self.question, self.action.as_deref().unwrap_or(&self.question), self.inaccessible_reason.as_deref().unwrap_or("Inspect the exact native request"));
        }
        if self.status == "awaiting_effects" {
            // The answer already exists; only its plan revision is missing.
            // Point at the task whose planning attempt publishes it.
            return format!("DM_PENDING: Decision {} is answered; its plan revision awaits a planning-only attempt of task {}: {}. No operator answer is needed; if {} is not dispatched, inspect it with `macc coordinator status`", self.id, self.owner_task_id, self.question, self.owner_task_id);
        }
        if self.status == "rejected" && self.action.is_some() {
            return format!("DM_PENDING: Response recorded; requested intervention unavailable (decision {}). {}. Work retained.", self.id, self.question);
        }
        format!(
            "DM_PENDING: Decision {} ({}) awaits operator resolution: {}",
            self.id, self.status, self.question
        )
    }
    pub(super) fn record_binding(&self, runtime: &mut crate::coordinator::model::TaskRuntime) {
        runtime.extra.remove(CAPTURE_SINCE);
        // Preserve the exact performer prerequisite when the same decision
        // changes presentation (pending, supervisor processing, external).
        let retained_reason = runtime
            .extra
            .get("decision_wait")
            .and_then(serde_json::Value::as_str)
            == Some(self.id.as_str())
            && runtime.last_error_origin.as_deref() == Some("precondition")
            && runtime
                .extra
                .get("decision_wait_reason")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|r| runtime.unmet_preconditions.iter().any(|c| c == r));
        runtime.extra.remove("checkpoint_previous_decision");
        runtime
            .extra
            .insert("decision_wait".into(), serde_json::json!(self.id));
        runtime.extra.insert(
            "decision_wait_status".into(),
            serde_json::json!(self.status),
        );
        runtime.extra.insert(
            "decision_wait_owner".into(),
            serde_json::json!(self.owner_task_id),
        );
        if let Some(action) = &self.action {
            runtime
                .extra
                .insert("decision_wait_action".into(), serde_json::json!(action));
        } else {
            runtime.extra.remove("decision_wait_action");
        }
        if !retained_reason {
            runtime.extra.insert(
                "decision_wait_reason".into(),
                serde_json::json!(self.reason()),
            );
        }
    }
    pub fn apply(&self, runtime: &mut crate::coordinator::model::TaskRuntime) {
        self.record_binding(runtime);
        runtime.set_status(crate::coordinator::RuntimeStatus::Idle);
        if self.task_id == self.owner_task_id
            && runtime.last_error_origin.as_deref() == Some("precondition")
            && runtime.last_error_code.as_deref() == Some("E903")
            && (!runtime.unmet_preconditions.is_empty()
                || !crate::coordinator::result_protocol::missing_precondition_explanation(
                    runtime.result_explanation.as_deref(),
                ))
        {
            // Preserve the performer's actual result. The durable request and action
            // are still available for diagnostics and normal decision reconciliation.
            return;
        }
        runtime.set_last_error_details("E903", "decisions", self.reason());
        runtime.last_error = Some(self.reason());
        runtime.completion_kind = Some("precondition_unmet".into());
        runtime.result_explanation = Some(self.reason());
        runtime.unmet_preconditions = vec![self.reason()];
    }
}

/// A legacy dependency diagnostic could copy its root's refresh marker.
/// Remove only that sentinel, preserving any real decision binding.
pub(crate) fn clear_inherited_refresh(
    runtime: &mut crate::coordinator::model::TaskRuntime,
) -> bool {
    if runtime
        .extra
        .get("decision_wait")
        .and_then(serde_json::Value::as_str)
        != Some("context_refresh")
    {
        return false;
    }
    clear_wait_binding(runtime);
    true
}

/// Catch requests created after the cycle's initial reconciliation.
pub fn refresh_waits(
    root: &Path,
    registry: &mut crate::coordinator::model::TaskRegistry,
) -> crate::Result<bool> {
    let mut changed = false;
    for task in &mut registry.tasks {
        if task.task_runtime.last_error_code.as_deref() == Some("E905") {
            changed |= clear_inherited_refresh(&mut task.task_runtime);
            continue;
        }
        if task.state == "blocked" && !task.task_runtime.extra.contains_key("decision_wait") {
            if let Some(pending) = pending_for_task(root, &task.id)? {
                if independent_consumer_failure(task, &pending.owner_task_id) {
                    continue;
                }
                pending.apply(&mut task.task_runtime);
                changed = true;
            } else if task
                .task_runtime
                .last_error_message
                .as_deref()
                .is_some_and(|e| e.contains("DM_STALE:"))
            {
                task.task_runtime
                    .extra
                    .insert("decision_wait".into(), serde_json::json!("context_refresh"));
                changed = true;
            }
        }
    }
    Ok(changed)
}

/// Only applicable native revisions are relevant to a cached human-gate diagnosis.
pub fn gate_revision(root: &Path, tasks: &[String]) -> crate::Result<Vec<serde_json::Value>> {
    if !policy(root)?.enabled {
        return Ok(vec![]);
    }
    let (store, plan) = active_plan(root)?;
    let mut result = Vec::new();
    for d in store.applicable_decisions(&plan)? {
        let mut applies = false;
        for task in tasks {
            applies |= store.decision_applies(&plan, &d, task)?;
        }
        if applies {
            result.push(serde_json::json!({"id":d.id,"version":d.version,"status":d.status}));
        }
    }
    result.sort_by_key(|v| v["id"].as_str().unwrap_or_default().to_owned());
    Ok(result)
}

/// Real human decisions keep an idle engine waiting. A scheduled native context
/// refresh also gets a cycle to run sync; sync clears that marker on refusal or
/// budget exhaustion. External recovery belongs to a stopped engine/supervisor.
pub fn human_wait_count(registry: &crate::coordinator::model::TaskRegistry) -> usize {
    let native_waits = registry.tasks.iter().filter(|task| {
        let runtime = &task.task_runtime;
        if runtime.last_error_code.as_deref() == Some("E905") {
            return false;
        }
        if task.state == "blocked" && runtime.last_error_origin.as_deref() == Some("phase_recovery")
        {
            return runtime
                .extra
                .get("phase_recovery_wait")
                .and_then(|v| v["since"].as_i64())
                .is_some_and(|at| {
                    (0..=1800).contains(&chrono::Utc::now().timestamp().saturating_sub(at))
                });
        }
        let human = runtime
            .extra
            .get("decision_wait_status")
            .and_then(serde_json::Value::as_str)
            == Some("pending_human");
        let refreshing = runtime
            .extra
            .get("native_context_refresh")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        match task.state.as_str() {
            "blocked" => human || refreshing,
            "todo" => human,
            _ => false,
        }
    });
    registry.waiting_approval_count() + native_waits.count()
}

#[cfg(test)]
mod handoff_tests {
    use super::*;
    use crate::coordinator::model::TaskRegistry;
    #[test]
    fn dependent_refresh_sentinels_do_not_cancel_the_roots_recovery_cycle() {
        use crate::coordinator::engine::{
            ControlPlaneLoopConfig, CoordinatorCounts, CoordinatorRunController,
        };
        let mut reg=TaskRegistry::from_value(&serde_json::json!({"tasks":[{"id":"ROOT","state":"blocked","task_runtime":{"last_error_code":"E903","last_error_origin":"decision_context_refresh","decision_wait":"context_refresh","native_context_refresh":true}}]})).unwrap();
        for i in 0..10 {
            reg.tasks.push(serde_json::from_value(serde_json::json!({"id":format!("CHILD-{i}"),"state":"blocked","dependencies":["ROOT"],"task_runtime":{"last_error_code":"E905","last_error_origin":"dependency","last_error_message":"Dependency ROOT: DM_STALE: binding changed","decision_wait":"context_refresh"}})).unwrap());
        }
        assert_eq!(
            human_wait_count(&reg),
            1,
            "legacy dependent markers must not terminate the run"
        );
        let mut controller = CoordinatorRunController::new(ControlPlaneLoopConfig {
            timeout: None,
            max_no_progress_cycles: 5,
        });
        let counts = CoordinatorCounts {
            total: 11,
            todo: 0,
            active: 0,
            blocked: 11,
            merged: 0,
            waiting_approval: human_wait_count(&reg),
        };
        assert!(controller.on_cycle_counts(counts, None).is_ok());
        let root = tempfile::tempdir().unwrap();
        assert!(refresh_waits(root.path(), &mut reg).unwrap());
        assert!(
            !refresh_waits(root.path(), &mut reg).unwrap(),
            "cleanup is idempotent and never recopies the root error into children"
        );
        assert!(reg.tasks.iter().skip(1).all(|t| !t
            .task_runtime
            .extra
            .contains_key("decision_wait")
            && t.state == "blocked"));
        reg.tasks[0]
            .task_runtime
            .extra
            .remove("native_context_refresh");
        assert_eq!(
            human_wait_count(&reg),
            0,
            "a rejected root refresh must still stop"
        );
        reg.tasks[0]
            .task_runtime
            .extra
            .insert("native_context_refresh".into(), serde_json::json!(true));
        reg.tasks.push(serde_json::from_value(serde_json::json!({"id":"EXTERNAL","state":"blocked","task_runtime":{"last_error_code":"E903","decision_wait":"real-device-request","decision_wait_status":"blocked_external"}})).unwrap());
        assert_eq!(
            human_wait_count(&reg),
            1,
            "an external prerequisite must not cancel an independent refresh"
        );
        reg.tasks.last_mut().unwrap().task_runtime.extra.insert(
            "decision_wait_status".into(),
            serde_json::json!("pending_human"),
        );
        assert_eq!(human_wait_count(&reg), 2);
    }
    #[test]
    fn external_prerequisite_cannot_masquerade_as_a_human_approval_wait() {
        use crate::coordinator::{
            engine::{ControlPlaneLoopConfig, CoordinatorCounts, CoordinatorRunController},
            model::TaskRegistry,
        };
        let registry = |status: &str| {
            TaskRegistry::from_value(&serde_json::json!({"tasks":[{"id":"A","state":"blocked","task_runtime":{"decision_wait":"request","decision_wait_status":status}}]})).unwrap()
        };
        assert_eq!(human_wait_count(&registry("pending_human")), 1);
        let mut refreshing = registry("context_refresh");
        refreshing.tasks[0]
            .task_runtime
            .extra
            .insert("native_context_refresh".into(), serde_json::json!(true));
        assert_eq!(
            human_wait_count(&refreshing),
            1,
            "allow native sync one cycle before terminal stall evaluation"
        );
        refreshing.tasks[0]
            .task_runtime
            .extra
            .remove("native_context_refresh");
        assert_eq!(
            human_wait_count(&refreshing),
            0,
            "failed refresh must hand off instead of idling forever"
        );
        let blocked = registry("blocked_external");
        assert_eq!(human_wait_count(&blocked), 0);
        let mut controller = CoordinatorRunController::new(ControlPlaneLoopConfig {
            timeout: None,
            max_no_progress_cycles: 5,
        });
        let result = controller.on_cycle_counts(
            CoordinatorCounts {
                total: 1,
                todo: 0,
                active: 0,
                blocked: 1,
                merged: 0,
                waiting_approval: human_wait_count(&blocked),
            },
            None,
        );
        assert!(result.unwrap_err().to_string().contains("blocked"));
    }
}
