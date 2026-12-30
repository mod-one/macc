use super::errors::ApiError;
use super::types::{ApiRegistryEvent, ApiRegistryTask, ApiRegistryTaskWorktree};
use super::WebState;
use axum::extract::{Path, State};
use axum::Json;
use macc_core::coordinator::model::{Task, TaskWorktree};
use macc_core::coordinator::CoordinatorEventRecord;
use macc_core::coordinator_storage::{
    operator::{self, Action},
    CoordinatorReader,
};
use macc_core::MaccError;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(super) struct RegistryTaskActionBody {
    kind: Option<String>,
    tool: Option<String>,
    expected_revision: Option<String>,
}

pub(super) async fn list_registry_tasks_handler(
    State(state): State<WebState>,
) -> std::result::Result<Json<Vec<ApiRegistryTask>>, ApiError> {
    let canonical = state
        .engine
        .load_canonical_config(&state.paths)
        .map_err(ApiError::from)?;
    let specs = macc_core::tool::ToolSpecLoader::new(
        macc_core::tool::ToolSpecLoader::default_search_paths(&state.paths.root),
    )
    .load_all_with_embedded()
    .0;
    let reader = macc_core::coordinator_storage::CoordinatorReader::configured(
        &state.paths,
        canonical.automation.coordinator.as_ref(),
        &Default::default(),
    )
    .map_err(ApiError::from)?;
    let mut snapshot = reader.snapshot().map_err(ApiError::from)?;
    macc_core::coordinator_storage::refresh_worker_heartbeats(&state.paths, &mut snapshot.registry)
        .map_err(ApiError::from)?;
    let events_by_task = collect_registry_events(&snapshot.events);
    let tasks = snapshot
        .registry
        .tasks
        .iter()
        .map(|task| {
            let mut api = task_to_api(
                task,
                reader.max_review_cycles,
                events_by_task
                    .get(task.id.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            )?;
            let (model, effort) =
                macc_core::coordinator::execution_labels::resolve(task, &canonical, &specs);
            api.model = Some(model);
            api.effort = Some(effort);
            api.result_explanation = reader.performer_result(task)?;
            Ok(api)
        })
        .collect::<macc_core::Result<Vec<_>>>()
        .map_err(ApiError::from)?;
    Ok(Json(tasks))
}

pub(super) async fn task_action_handler(
    State(state): State<WebState>,
    Path((task_id, action)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    body: Option<Json<RegistryTaskActionBody>>,
) -> std::result::Result<Json<ApiRegistryTask>, ApiError> {
    apply_action(state, task_id, &action, headers, body).await
}

pub(super) async fn apply_action(
    state: WebState,
    task_id: String,
    action: &str,
    headers: axum::http::HeaderMap,
    body: Option<Json<RegistryTaskActionBody>>,
) -> std::result::Result<Json<ApiRegistryTask>, ApiError> {
    crate::commands::web::mutation_gate::require_project_owner(&state, &headers)?;
    let action = action.trim().to_ascii_lowercase();
    let body = body.map(|payload| payload.0).unwrap_or_default();
    if let Some(kind) = body.kind.as_deref() {
        if !kind.trim().is_empty() && kind.trim().to_ascii_lowercase() != action {
            return Err(ApiError::validation(format!(
                "registry action body kind '{}' does not match path action '{}'",
                kind, action
            )));
        }
    }

    // SQLite may wait for another writer. Never block the HTTP executor.
    tokio::task::spawn_blocking(move || {
        let config = if state
            .paths
            .config_path
            .try_exists()
            .map_err(|e| ApiError::validation(e.to_string()))?
        {
            state.engine.load_canonical_config(&state.paths)?
        } else {
            macc_core::config::CanonicalConfig::default()
        };
        let cfg = config.automation.coordinator.as_ref();
        let reader = CoordinatorReader::configured(&state.paths, cfg, &Default::default())?;
        let command = match action.as_str() {
            "requeue" | "retry" => Action::Requeue,
            "reassign" => Action::Reassign(body.tool.unwrap_or_default()),
            "abandon" => Action::Abandon,
            "run-testing" => Action::Testing,
            "run-review" => Action::Review {
                limit: cfg.and_then(|c| c.max_review_cycles),
                testing_enabled: cfg.is_some_and(|c| c.phases.testing.enabled),
            },
            other => {
                return Err(ApiError::validation(format!(
                    "unsupported registry action '{other}'"
                )))
            }
        };

        // This read supplies response history and a baseline for old clients.
        // Never publish it. The writer validates the task again inside its transaction.
        let snapshot = reader.snapshot()?;
        let expected = match body.expected_revision {
            Some(revision) => revision,
            None => operator::revision(
                snapshot
                    .registry
                    .find_task(&task_id)
                    .ok_or_else(|| not_found_task(&task_id))?,
            )?,
        };
        let updated = operator::edit_task(&reader, &task_id, &expected, command).map_err(
            |error| match error {
                MaccError::Coordinator {
                    code: operator::STALE,
                    message,
                } => ApiError::conflict(message, Some(json!({"taskId": task_id}))),
                MaccError::Coordinator {
                    code: operator::MISSING,
                    ..
                } => not_found_task(&task_id),
                other => ApiError::from(other),
            },
        )?;
        let events = collect_registry_events(&snapshot.events);
        Ok(Json(task_to_api(
            &updated,
            reader.max_review_cycles,
            events
                .get(task_id.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        )?))
    })
    .await
    .map_err(|e| ApiError::validation(e.to_string()))?
}

pub(super) fn task_to_api(
    task: &Task,
    limit: Option<usize>,
    events: &[ApiRegistryEvent],
) -> macc_core::Result<ApiRegistryTask> {
    Ok(ApiRegistryTask {
        revision: operator::revision(task)?,
        id: task.id.clone(),
        title: task.title.clone(),
        priority: task.priority.clone(),
        state: task.state.clone(),
        tool: task.tool.clone(),
        model: None,
        effort: None,
        attempts: task.task_runtime.attempt,
        review_summary: task
            .task_runtime
            .review_usage
            .as_ref()
            .map(|usage| usage.summary()),
        started_at: task.task_runtime.task_started_at().map(str::to_owned),
        phase_started_at: task.task_runtime.phase_started_at.clone(),
        heartbeat: task.task_runtime.last_heartbeat.clone(),
        delayed_until: task.task_runtime.delayed_until.clone(),
        current_phase: task.task_runtime.current_phase.clone(),
        last_error: task.task_runtime.last_error.clone(),
        last_error_code: task.task_runtime.last_error_code.clone(),
        retained_attempt: task.retained_attempt_summary(),
        retry_block_reason: macc_core::coordinator::failure_retry::Retry::plan(task, limit)
            .err()
            .map(|e| e.to_string()),
        checkpoint_prelaunch: macc_core::session_store::checkpoints::recovery::prelaunch_block(
            task,
        ),
        result_explanation: task.task_runtime.result_explanation.clone(),
        gate_verdict: task
            .task_runtime
            .gate_verdict
            .map(|value| format!("{value:?}").to_ascii_lowercase()),
        gate_required_verdict: task
            .gate
            .as_ref()
            .map(|gate| format!("{:?}", gate.required_verdict).to_ascii_lowercase()),
        external_block_reason: task
            .blocked_on_external
            .as_ref()
            .map(|block| block.reason.clone()),
        external_block_clears_when: task
            .blocked_on_external
            .as_ref()
            .map(|block| block.clears_when.clone()),
        external_block_tracking_id: task
            .blocked_on_external
            .as_ref()
            .and_then(|block| block.tracking_id.clone()),
        external_block_source: task
            .blocked_on_external
            .as_ref()
            .map(|block| format!("{:?}", block.source).to_ascii_lowercase()),
        description: task
            .extra
            .get("description")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        objective: task
            .extra
            .get("objective")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        result: task
            .extra
            .get("result")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        steps: task
            .extra
            .get("steps")
            .and_then(|v| v.as_array())
            .map(|v| {
                v.iter()
                    .filter_map(|s| s.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        notes: task
            .extra
            .get("notes")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        assignee: task.assignee.clone(),
        worktree: task.worktree.as_ref().map(worktree_to_api),
        events: events.to_vec(),
        updated_at: task.updated_at.clone(),
    })
}

fn worktree_to_api(worktree: &TaskWorktree) -> ApiRegistryTaskWorktree {
    ApiRegistryTaskWorktree {
        worktree_path: worktree.worktree_path.clone(),
        branch: worktree.branch.clone(),
        base_branch: worktree.base_branch.clone(),
        last_commit: worktree.last_commit.clone(),
        session_id: worktree.session_id.clone(),
    }
}

pub(super) fn collect_registry_events(
    events: &[CoordinatorEventRecord],
) -> BTreeMap<&str, Vec<ApiRegistryEvent>> {
    let mut out = BTreeMap::new();
    for event in events {
        let Some(task_id) = event
            .task_id
            .as_deref()
            .filter(|task_id| !task_id.is_empty())
        else {
            continue;
        };
        out.entry(task_id)
            .or_insert_with(Vec::new)
            .push(ApiRegistryEvent {
                event_id: Some(event.event_id.clone()).filter(|event_id| !event_id.is_empty()),
                event_type: event.event_type.clone(),
                ts: Some(event.ts.clone()).filter(|ts| !ts.is_empty()),
                status: Some(event.status.clone()).filter(|status| !status.is_empty()),
                severity: event.severity().map(ToString::to_string),
                message: event.message().map(ToString::to_string),
            });
    }
    out
}

pub(super) fn not_found_task(task_id: &str) -> ApiError {
    ApiError::not_found(
        format!("task '{}' was not found in the registry", task_id),
        Some(Value::Object(
            [("taskId".to_string(), Value::String(task_id.to_string()))]
                .into_iter()
                .collect(),
        )),
    )
}
