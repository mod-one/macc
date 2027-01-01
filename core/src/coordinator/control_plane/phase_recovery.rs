//! Rebuild a stopped phase only from the native writer's attempt-bound records.
//! Session reuse by itself never proves that a provider invocation can continue.
use crate::coordinator::{decisions, engine, model::Task, review_budget, WorkflowState};
use crate::coordinator_storage::{CoordinatorStoragePaths, EventQuery, SqliteStorage};
use crate::session_store::{self, checkpoints::recovery};
use crate::{ProjectPaths, Result};
use serde_json::{json, Value};
use std::{ops::ControlFlow, path::Path};

const OBSERVATION: &str = "review_recovery";

/// Called under the phase driver, never for a job still being collected.
pub(crate) fn reconcile(root: &Path, task: &mut Task, limit: Option<usize>, now: &str) -> bool {
    if task.manual_review_held()
        || task.is_merged()
        || task.task_runtime.pid.is_some()
        || task.state == "abandoned"
    {
        return false;
    }
    let rt = &task.task_runtime;
    if !rt.extra.contains_key("phase_recovery_wait")
        && !(rt.current_phase.as_deref() == Some("review") && rt.reserved_review_attempts() > 0)
        && !(rt.current_phase.as_deref() == Some("dev")
            && rt.completion_kind.as_deref() == Some("success_with_changes"))
    {
        return false;
    }
    let before = task.clone();
    // A resource wait preserves the precise source state. Restore it only in
    // this local copy, under the driver lock, before repeating all checks.
    if task.state == "blocked"
        && task.task_runtime.last_error_origin.as_deref() == Some("phase_recovery")
    {
        let Some(wait) = task.task_runtime.extra.get("phase_recovery_wait").cloned() else {
            return false;
        };
        if wait["claim"] != json!(task.task_runtime.claim_id)
            || wait["branch"] != json!(task.branch())
            || wait["worker"] != json!(task.worktree_path())
            || wait["generation"] != json!(task.task_runtime.heartbeat_source)
            || task.task_runtime.extra.contains_key("decision_wait")
            || task.blocked_on_external.is_some()
        {
            return false;
        }
        let Some(state) = wait["state"].as_str() else {
            return false;
        };
        task.state = state.to_owned();
        let rt = &mut task.task_runtime;
        rt.last_error_code = wait["code"].as_str().map(str::to_owned);
        rt.last_error_origin = wait["origin"].as_str().map(str::to_owned);
        rt.last_error_message = wait["reason"].as_str().map(str::to_owned);
        rt.last_error = wait["error"].as_str().map(str::to_owned);
        rt.extra.remove("phase_recovery_wait");
    }
    if let Err(cause) = recover(root, task, limit, now) {
        // Keep a previous refusal in evidence. A failed recovery must not
        // approve the candidate or start another worker in this advance.
        let reason = cause.to_string();
        let temporary = reason.contains(crate::prd_queue::reporting::RESOURCE_WAIT)
            || session_store::checkpoints::capture_wait(&cause)
            || reason.contains("MACC_SESSION_AUTHORITY_BUSY");
        preserve_stop(task);
        if temporary {
            let at = before
                .task_runtime
                .extra
                .get("phase_recovery_wait")
                .and_then(|v| v["since"].as_i64())
                .unwrap_or_else(|| chrono::Utc::now().timestamp());
            let rt = &task.task_runtime;
            let wait = json!({"since":at,"claim":rt.claim_id,"branch":task.branch(),"worker":task.worktree_path(),
                "generation":rt.heartbeat_source,"state":task.state,"code":rt.last_error_code,"origin":rt.last_error_origin,
                "reason":rt.last_error_message,"error":rt.last_error});
            task.task_runtime
                .extra
                .insert("phase_recovery_wait".into(), wait);
        }
        task.set_workflow_state(WorkflowState::Blocked);
        task.task_runtime
            .set_last_error_details("E903", "phase_recovery", &reason);
        task.task_runtime.last_error = Some(reason);
    }
    *task != before
}

fn preserve_stop(task: &mut Task) {
    let rt = &mut task.task_runtime;
    if rt.last_error_code.is_some() {
        rt.extra.insert("previous_phase_stop".into(),json!({"code":rt.last_error_code,"reason":rt.last_error_message,"origin":rt.last_error_origin}));
    }
}

fn recover(root: &Path, task: &mut Task, limit: Option<usize>, now: &str) -> Result<()> {
    let rt = &task.task_runtime;
    let reserved = rt.reserved_review_attempts();
    let review =
        rt.current_phase.as_deref() == Some("review") && reserved > 0 && rt.review_needs_verdict();
    if !review && (!task.is_active() || rt.current_phase.as_deref() != Some("dev")) {
        return Ok(());
    }
    if task.blocked_on_external.is_some()
        || task.gate.is_some()
        || rt.extra.contains_key("decision_wait")
    {
        return Ok(());
    }
    if review && session_store::is_sqlite(root)? {
        session_store::recover(root)?;
        if let Some(worker) = task.worktree_path() {
            if session_store::checkpoints::task_busy(root, &task.id)?
                || session_store::checkpoints::worker_busy(root, Path::new(worker))?
            {
                return Err(crate::MaccError::Validation(format!("{} Checkpoint capture in progress; review reservation retained until publication",crate::prd_queue::reporting::RESOURCE_WAIT)));
            }
            if session_store::worktree_leased(root, worker)? {
                return Err(crate::MaccError::Validation(format!("{} Review reservation retained while the worker is leased; waiting for verified release or dead-owner expiry",crate::prd_queue::reporting::RESOURCE_WAIT)));
            }
        }
    }
    let retained_revision = task.last_commit().map(str::to_owned);
    recovery::development::publish(root, task)?;
    if !review {
        return Ok(());
    }
    let Some(pin) = task
        .task_runtime
        .extra
        .get("decision_context")
        .filter(|p| p["phase"] == "review")
    else {
        return Ok(());
    };
    let (Some(attempt), Some(plan)) = (pin["attempt_id"].as_str(), pin["plan_id"].as_str()) else {
        return Ok(());
    };
    let Some((status, record)) = terminal(root, task, attempt)? else {
        return Ok(());
    };
    let (mut store, current_plan) = decisions::active_plan(root)?;
    if current_plan.id != plan {
        return Ok(());
    }
    let Some(receipt) = store.review_receipt(plan, attempt)? else {
        return Ok(());
    };
    let context = store.read_context(plan, attempt, "review")?;
    if context.task_id != task.id
        || receipt.context_digest != context.context_digest
        || pin["digest"] != context.context_digest
    {
        return Ok(());
    }
    let binding = &record["review"];
    let rt = &task.task_runtime;
    let worker = Path::new(
        task.worktree_path()
            .ok_or_else(|| decisions::error("Missing retained review worktree"))?,
    );
    let head = crate::git::head_commit(worker)?;
    let count = if binding.is_null() {
        // Legacy evidence cannot release speculative retries. A single
        // suspended slot plus a matching spawn proves exactly one start.
        if reserved != 1 || status != "suspended" {
            return Ok(());
        }
        1
    } else {
        if rt.claim_id.is_none()
            || rt.heartbeat_source.is_none()
            || binding["claim"] != json!(rt.claim_id)
            || binding["worker"] != json!(task.worktree_path())
            || binding["branch"] != json!(task.branch())
            || binding["generation"] != json!(rt.heartbeat_source)
            || binding["head"] != head
        {
            return Ok(());
        }
        let Some(n) = binding["started"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0 && *n <= reserved)
        else {
            return Ok(());
        };
        n
    };
    let observed = json!({"attempt":attempt,"receipt":receipt.completion_status,"acknowledged":receipt.acknowledged,
        "reserved":reserved,"started":count,"status":status,"revision":head,"retained_revision":rt.extra.get(recovery::development::PUBLISHED).and_then(|v|v["parent"].as_str()).or(retained_revision.as_deref()),
        "development":rt.extra.get(recovery::development::PUBLISHED),"lease":"idle","exit_code":record["exit_code"]});
    let verdict = match status.as_str() {
        "validated" if receipt.completion_status == "accepted" => Some(engine::ReviewVerdict::Ok),
        "changes_requested"
            if matches!(
                receipt.completion_status.as_str(),
                "accepted" | "changes_requested"
            ) =>
        {
            Some(engine::ReviewVerdict::ChangesRequested)
        }
        "suspended" | "process_failed" | "validation_failed" | "output_incomplete" => None,
        _ => return Ok(()),
    };
    if let Some(verdict) = verdict {
        // Finish only the existing invocation's postchecks. Never launch a
        // provider from a transcript, session ID or checkpoint ACK.
        if !receipt.acknowledged
            || !matches!(task.state.as_str(), "testing" | "reviewing" | "in_progress")
            || receipt
                .reviewed_commit
                .as_ref()
                .is_some_and(|sha| sha != &head)
            || decisions::pending_for_task(root, &task.id)?.is_some()
        {
            return Ok(());
        }
        recovery::preview_decision_context(root, &task.id)?;
        store.attest_review_artifact(plan, attempt, worker, &head)?;
        task.task_runtime.settle_review_attempts(count);
        if let Some(review) = &mut task.task_runtime.retained_review {
            review.approved_commit = (verdict == engine::ReviewVerdict::Ok).then_some(head);
        }
        engine::apply_review_phase_success_typed(task, verdict, now)?;
        if verdict == engine::ReviewVerdict::ChangesRequested {
            super::compliance_diagnostic::handoff_task(root, task)?;
        }
    } else {
        let eligible = matches!(task.state.as_str(), "testing" | "reviewing" | "in_progress")
            || (task.state == "blocked"
                && rt.last_error_code.as_deref() == Some("DM_CONTEXT")
                && rt.last_error_origin.as_deref() == Some("decisions")
                && receipt.completion_status == "issued");
        task.task_runtime.settle_review_attempts(count);
        task.task_runtime
            .mark_incomplete_review(status == "suspended");
        if eligible {
            preserve_stop(task);
            if let Some(max) = limit.filter(|max| task.task_runtime.reviews_used() >= *max) {
                review_budget::block(task, max, now);
            } else {
                task.set_workflow_state(WorkflowState::Testing);
                task.task_runtime.clear_last_error_details();
                task.task_runtime.last_error = None;
            }
        }
    }
    task.task_runtime.extra.insert(OBSERVATION.into(), observed);
    Ok(())
}

fn terminal(root: &Path, task: &Task, attempt: &str) -> Result<Option<(String, Value)>> {
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(
        &ProjectPaths::from_root(root),
    ));
    let mut result = None;
    let mut run = None;
    let mut dispatched = false;
    storage.scan_events_newest_first(
        EventQuery {
            task_id: Some(&task.id),
            skip_heartbeats: true,
            ..Default::default()
        },
        |event| {
            if event.phase.as_deref() != Some("review") || event.source != "coordinator:native" {
                return ControlFlow::Continue(());
            }
            match event.event_type.as_str() {
                "phase_output_recorded" if result.is_none() => {
                    let Some(data) = event.payload["message"]
                        .as_str()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    else {
                        return ControlFlow::Break(());
                    };
                    if data["attempt"] != attempt {
                        return ControlFlow::Break(());
                    }
                    run = event.run_id;
                    result = Some((event.status, data));
                }
                "phase_dispatched" => {
                    dispatched = event.payload["attempt_id"] == attempt
                        && event.status == "started"
                        && event.run_id.is_some()
                        && event.run_id == run
                        && result.as_ref().is_some_and(|(_, data)| {
                            // Old writers did not include a generation. Only
                            // accept a dispatch from the original owner run.
                            !data["review"].is_null()
                                || (run == task.task_runtime.run_id
                                    && event.coordinator_epoch.is_some()
                                    && event.coordinator_epoch
                                        == task.task_runtime.coordinator_epoch)
                        });
                    return ControlFlow::Break(());
                }
                _ => {}
            }
            ControlFlow::Continue(())
        },
    )?;
    Ok(result.filter(|_| dispatched))
}
