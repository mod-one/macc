//! Evidence of execution after a supervised response. Issuing a prompt is
//! preparation. Only the assigned performer or a native spawn proves a start.
use super::ContextPackage;
use crate::coordinator::model::Task;
use crate::coordinator_storage::{CoordinatorStoragePaths, EventQuery, SqliteStorage};
use crate::{ProjectPaths, Result};
use std::ops::ControlFlow;
use std::path::Path;

pub(super) fn started_at(
    root: &Path,
    task: &Task,
    context: &ContextPackage,
    issued_at: chrono::DateTime<chrono::FixedOffset>,
) -> Result<Option<String>> {
    let rt = &task.task_runtime;
    let Some(pin) = rt.extra.get("decision_context") else {
        return Ok(None);
    };
    if !task.is_active()
        || rt.current_phase.as_deref() != Some(&context.phase)
        || pin["plan_id"] != context.plan_id
        || pin["attempt_id"] != context.attempt_id
        || pin["phase"] != context.phase
        || pin["digest"] != context.context_digest
    {
        return Ok(None);
    }
    let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(
        &ProjectPaths::from_root(root),
    ));
    let Some(run) = storage.get_latest_coordinator_run()?.filter(|run| {
        matches!(run.status.as_str(), "running" | "draining") && run.stopped_at.is_none()
    }) else {
        return Ok(None);
    };
    if context.phase == "dev" {
        return Ok(rt
            .started_at
            .clone()
            .filter(|_| performer(task, context, &run)));
    }

    // Native phases keep the old dev claim, even across a coordinator restart.
    // The latest spawn must name this decision attempt and the actual new run.
    if !matches!(
        (context.phase.as_str(), task.state.as_str()),
        ("fix", "changes_requested")
            | ("test", "in_progress")
            | (
                "review",
                "in_progress" | "testing" | "reviewing" | "pr_open"
            )
    ) {
        return Ok(None);
    }
    let mut started = None;
    storage.scan_events_newest_first(
        EventQuery {
            task_id: Some(&task.id),
            event_type: Some("phase_dispatched"),
            ..Default::default()
        },
        |event| {
            if event.source == "coordinator:native"
                && event.status == "started"
                && event.run_id.as_deref() == Some(&run.run_id)
                && event.coordinator_epoch == Some(run.epoch)
                && event.phase.as_deref() == Some(&context.phase)
                && event.payload["attempt_id"] == context.attempt_id
                && chrono::DateTime::parse_from_rfc3339(&event.ts).is_ok_and(|ts| ts >= issued_at)
            {
                started = Some(event.ts);
            }
            ControlFlow::Break(())
        },
    )?;
    Ok(started)
}

#[cfg(target_os = "linux")]
fn performer(
    task: &Task,
    context: &ContextPackage,
    run: &crate::coordinator_storage::CoordinatorRun,
) -> bool {
    use crate::process_ownership::launched_group::Scope;
    let rt = &task.task_runtime;
    let Some(group) = &rt.performer_group else {
        return false;
    };
    matches!(task.state.as_str(), "claimed" | "in_progress")
        && rt.status.as_deref() == Some("running")
        && rt.claim_id.as_deref() == Some(&context.attempt_id)
        && rt.run_id.as_deref() == Some(&run.run_id)
        && rt.coordinator_epoch == Some(run.epoch)
        && group.scope == Scope::PerformerGroup
        && rt.pid == Some(group.leader.into())
        && group
            .matches_launch(&[
                format!("MACC_EVENT_TASK_ID={}", task.id),
                format!("MACC_CLAIM_ID={}", context.attempt_id),
                format!("COORDINATOR_RUN_ID={}", run.run_id),
                format!("COORDINATOR_EPOCH={}", run.epoch),
            ])
            .unwrap_or(false)
}

// Without generation verification, fall through to normal retained validation.
#[cfg(not(target_os = "linux"))]
fn performer(_: &Task, _: &ContextPackage, _: &crate::coordinator_storage::CoordinatorRun) -> bool {
    false
}
