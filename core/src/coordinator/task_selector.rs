mod dependency_paths;
use crate::coordinator::model::{Task, TaskRegistry};
use crate::coordinator::rate_limit::{is_task_delayed, is_tool_throttled, ToolThrottleRegistry};
use dependency_paths::{dependency_paths, is_blocked_dependency};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskSelectorConfig {
    pub quota_keys: std::sync::Arc<crate::coordinator::quota_scope::TaskKeys>,
    pub enabled_tools: Vec<String>,
    pub tool_priority: Vec<String>,
    pub max_parallel_per_tool: HashMap<String, usize>,
    pub tool_specializations: HashMap<String, Vec<String>>,
    pub max_parallel: usize,
    pub default_tool: String,
    pub default_base_branch: String,
    /// Current wall-clock timestamp in ISO 8601 / RFC 3339 format (e.g.
    /// `"2026-03-18T12:00:00Z"`).  When set, tasks whose `delayed_until` is
    /// still in the future are excluded from dispatch.  An empty string
    /// disables the delay filter (all tasks are eligible).
    pub now: String,
    /// Per-tool throttle state used to filter out currently rate-limited tools.
    /// Empty map disables throttle filtering.
    pub throttle_registry: ToolThrottleRegistry,
    /// When `true`, `pick_tool()` will skip throttled tools and select the
    /// next available tool in priority order (fallback routing).
    pub rate_limit_fallback_enabled: bool,
    /// Task IDs known to be merged from outside the current registry — typically
    /// prior PRD lots whose commits live on the reference branch. Used to
    /// satisfy cross-lot dependency edges that would otherwise look "unmet"
    /// because the dependency target isn't part of this registry's `tasks`.
    pub external_merged_ids: HashSet<String>,
    /// How many times a task parked by the same-worktree retry path may be
    /// re-dispatched into its existing worktree. Beyond this the task is left
    /// for `apply_stale_heartbeat_policy` / operator action rather than being
    /// retried forever. `0` disables implementation-error resume. Availability
    /// cooldowns always retain their worktree and do not consume this budget.
    pub max_same_worktree_retries: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedTask {
    pub id: String,
    pub title: String,
    pub tool: String,
    pub base_branch: String,
    /// `true` when the selected tool differs from the primary (highest-priority)
    /// tool due to throttle filtering (RL-ROUTE-005 fallback routing).
    pub is_fallback: bool,
    /// Set when the task is being re-dispatched into the worktree it already
    /// holds, after a tool reported `error_with_changes` on top of committed
    /// work. The dispatcher must resume in this worktree rather than acquiring
    /// (and resetting) a pool slot, or the commits would be stranded.
    pub resume_worktree: Option<ResumeWorktree>,
}

/// The worktree a parked task must resume in. See
/// [`crate::coordinator::model::Task::is_awaiting_same_worktree_retry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeWorktree {
    pub path: String,
    pub branch: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchBlockReason {
    ActivePriorityZero { task_id: String },
    ReadyPriorityZeroBlocked { task_id: String },
}

pub fn dispatch_block_reason(
    registry: &Value,
    config: &TaskSelectorConfig,
) -> Option<DispatchBlockReason> {
    let typed = TaskRegistry::from_value(registry).ok()?;
    dispatch_block_reason_typed(&typed, config)
}

pub fn dispatch_block_reason_typed(
    registry: &TaskRegistry,
    config: &TaskSelectorConfig,
) -> Option<DispatchBlockReason> {
    match next_dispatch(registry, config) {
        NextDispatch::Blocked(reason) => Some(reason),
        _ => None,
    }
}

pub fn select_next_ready_task(
    registry: &Value,
    config: &TaskSelectorConfig,
) -> Option<SelectedTask> {
    let typed = TaskRegistry::from_value(registry).ok()?;
    select_next_ready_task_typed(&typed, config)
}

pub fn select_next_ready_task_typed(
    registry: &TaskRegistry,
    config: &TaskSelectorConfig,
) -> Option<SelectedTask> {
    match next_dispatch(registry, config) {
        NextDispatch::Ready(task) => Some(task),
        _ => None,
    }
}

enum NextDispatch {
    Ready(SelectedTask),
    Blocked(DispatchBlockReason),
    Idle,
}

fn next_dispatch(registry: &TaskRegistry, config: &TaskSelectorConfig) -> NextDispatch {
    let active_tasks: Vec<&Task> = registry
        .tasks
        .iter()
        .filter(|task| task.is_active())
        .collect();
    if let Some(task) = active_tasks.iter().find(|task| task.priority_rank() == 0) {
        return NextDispatch::Blocked(DispatchBlockReason::ActivePriorityZero {
            task_id: task.id.clone(),
        });
    }
    let has_active_tasks = !active_tasks.is_empty();
    if config.max_parallel > 0 && active_tasks.len() >= config.max_parallel {
        return NextDispatch::Idle;
    }

    let satisfied_ids = effective_dependency_ids(registry, config.external_merged_ids.iter());

    let mut active_by_tool: HashMap<String, usize> = HashMap::new();
    for task in active_tasks {
        if let Some(tool) = task.task_tool() {
            *active_by_tool.entry(tool.to_string()).or_insert(0) += 1;
        }
    }

    let mut candidates: Vec<(i32, String, String, SelectedTask)> = Vec::new();

    for task in &registry.tasks {
        if task.manual_review_held() {
            continue;
        }
        if task.workflow_state() != Some(crate::coordinator::WorkflowState::Todo) {
            continue;
        }
        // A human approval gate is a checkpoint, not work: it is moved to
        // `waiting_approval` by `reconcile_human_gates` and must never reach a
        // performer, even if reconciliation has not run yet this cycle.
        if task.is_human_approval_gate() {
            continue;
        }
        // A `todo` task normally must not carry a worktree -- that would mean it
        // is still assigned somewhere. The one exception is a task parked for a
        // same-worktree retry, which keeps its worktree on purpose so the retry
        // can resume on top of commits the tool already made.
        if detached_retry_exhausted(task, config.max_same_worktree_retries) {
            continue;
        }
        let resume_worktree = if task.has_worktree_attached() {
            match resume_worktree_for(task, config.max_same_worktree_retries) {
                Some(resume) => Some(resume),
                None => continue,
            }
        } else {
            None
        };
        if task.id.is_empty() {
            continue;
        }
        if unmet_dependency(task, &satisfied_ids).is_some() {
            continue;
        }
        if registry.conflicting_locks(task).next().is_some() {
            continue;
        }
        if write_scope_holder(task, registry).is_some() {
            continue;
        }
        if is_task_delayed(task, &config.now) {
            continue;
        }

        let Some((tool, is_fallback)) = pick_tool(task, config, &active_by_tool) else {
            continue;
        };

        // Reserve the next exclusive slot only after every dispatch check passes.
        let priority = task.priority_rank();
        if priority == 0 && has_active_tasks {
            return NextDispatch::Blocked(DispatchBlockReason::ReadyPriorityZeroBlocked {
                task_id: task.id.clone(),
            });
        }

        candidates.push((
            priority,
            task.category().unwrap_or("zzz").to_string(),
            task.id.clone(),
            SelectedTask {
                id: task.id.clone(),
                title: task.title.clone().unwrap_or_default(),
                tool,
                base_branch: task.base_branch(&config.default_base_branch),
                is_fallback,
                resume_worktree,
            },
        ));
    }

    candidates.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
    candidates
        .into_iter()
        .next()
        .map_or(NextDispatch::Idle, |(_, _, _, task)| {
            NextDispatch::Ready(task)
        })
}

// Registries written before unfinished edits were pinned may lack the worktree.
fn detached_retry_exhausted(task: &Task, limit: usize) -> bool {
    !task.has_worktree_attached()
        && task.task_runtime.completion_kind.as_deref() == Some("error_with_changes")
        && (limit == 0 || task.task_runtime.retries_count() > limit)
}

/// Return the worktree a parked task should resume in, or `None` when the task
/// is not a same-worktree retry candidate or has exhausted its attempts.
///
/// The attempt counter is advanced when the task is parked (see
/// `engine::transitions`), so a task that keeps failing stops being selected
/// instead of cycling forever against the same broken state.
pub(crate) fn resume_worktree_for(task: &Task, max_retries: usize) -> Option<ResumeWorktree> {
    if !task.is_awaiting_same_worktree_retry() {
        return None;
    }
    if !task.is_awaiting_tool_availability_retry()
        && (!task.is_awaiting_repair_resume()
            || task.task_runtime.completion_kind.as_deref() == Some("error_with_changes"))
        && (max_retries == 0 || task.task_runtime.retries_count() > max_retries)
    {
        return None;
    }
    Some(ResumeWorktree {
        path: task.worktree_path()?.to_string(),
        branch: task.branch()?.to_string(),
    })
}

/// Why one `todo` task could not be dispatched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnschedulableTask {
    pub id: String,
    /// Human-readable cause, mirroring the filter that rejected the task.
    pub reason: String,
    /// Branch still attached to the task, when it holds one. The caller can
    /// enrich the reason with how much unmerged work is sitting on it.
    pub branch: Option<String>,
    pub cause: DispatchWait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchWait {
    BlockedRoot,
    BlockedDependency,
    ApprovalDependency,
    Other,
}

fn blocked_task_reason(task: &Task) -> String {
    if task.manual_review_held() {
        return task.review_instructions();
    }
    if task.workflow_state() == Some(crate::coordinator::WorkflowState::Rejected) {
        let by = task
            .task_runtime
            .approval
            .as_ref()
            .and_then(|state| {
                state
                    .effective
                    .iter()
                    .rev()
                    .find(|a| a.decision == crate::coordinator::model::ApprovalDecision::Rejected)
                    .cloned()
            })
            .map(|a| {
                format!(
                    " by {} ({}){}",
                    a.actor,
                    a.role,
                    a.reason
                        .as_deref()
                        .map(|r| format!(": {r}"))
                        .unwrap_or_default()
                )
            })
            .unwrap_or_default();
        return format!("approval gate rejected{by} [E909]");
    }
    if task.is_merged() && !task.gate_verdict_satisfies_dependencies() {
        let verdict = task
            .task_runtime
            .gate_verdict
            .map(|value| format!("{value:?}").to_ascii_lowercase())
            .unwrap_or_else(|| "missing".to_string());
        return format!("gate verdict is {verdict}; an accepted verdict is required");
    }
    let code =
        crate::coordinator::phase_diagnostics::effective_code(task).unwrap_or("unknown error");
    // A checkout failure supersedes historical performer evidence, including
    // retained E902 explanations from registries written by older coordinators.
    if matches!(
        task.task_runtime.last_error_origin.as_deref(),
        Some("retained_checkout" | "worktree_ownership")
    ) {
        if let Some(reason) = task.task_runtime.last_error_message.as_deref() {
            return format!("blocked ({code}): {reason}");
        }
    }
    // Structured evidence outranks the normalized error text, which is often
    // just the truncated head of a performer log.
    let preconditions: Vec<&str> = task
        .task_runtime
        .unmet_preconditions
        .iter()
        .map(|item| item.trim())
        .filter(|item| !item.is_empty())
        .collect();
    if code == "E903" && !preconditions.is_empty() {
        let detail = super::engine::transitions::describe_unmet_preconditions(
            &task.id,
            &task.task_runtime.unmet_preconditions,
            task.task_runtime.result_explanation.as_deref(),
        );
        return format!("{detail} [{code}]");
    }
    if code != "E903" && !preconditions.is_empty() {
        return format!(
            "blocked ({code}): unmet precondition{}: {}",
            if preconditions.len() == 1 { "" } else { "s" },
            preconditions.join("; ")
        );
    }
    let active_phase_error = task
        .task_runtime
        .current_phase
        .as_deref()
        .is_some_and(|p| p != "dev")
        || task
            .task_runtime
            .last_error_origin
            .as_deref()
            .is_some_and(|o| o == "decisions" || o == "phase");
    let message = task
        .task_runtime
        .result_explanation
        .as_deref()
        .map(str::trim)
        .filter(|value| {
            crate::coordinator::result_protocol::valid_explanation(value)
                && code != "E903"
                && !active_phase_error
        })
        .or(task.task_runtime.last_error_message.as_deref())
        .or(task.task_runtime.last_error.as_deref())
        .filter(|value| !value.is_empty())
        .unwrap_or("no blocking explanation was recorded");
    if code == "E903" {
        // Not a failure: the recorded message already reads "Task X cannot be
        // implemented because …" with the conditions listed. Keep it intact
        // so the operator sees the conditions, not a "blocked" label.
        return format!("{message} [{code}]");
    }
    format!("blocked ({code}): {message}")
}

/// Explain why no `todo` task was dispatchable.
///
/// This mirrors [`select_next_ready_task_typed`]'s filters one-for-one and lives
/// beside them deliberately: a stall diagnosis that drifts from the real
/// selection rules is worse than none, because it sends the operator after the
/// wrong cause.
///
/// Used to turn the coordinator's "made no progress for N cycles" abort — which
/// reports only counts — into a message that names each stuck task and its
/// cause.
pub fn diagnose_unschedulable_tasks(
    registry: &TaskRegistry,
    config: &TaskSelectorConfig,
) -> Vec<UnschedulableTask> {
    let mut out = Vec::new();

    // A global block reason applies to the whole dispatch pass, not one task.
    if let Some(reason) = dispatch_block_reason_typed(registry, config) {
        out.push(UnschedulableTask {
            id: "-".to_string(),
            reason: format!("dispatch blocked: {:?}", reason),
            branch: None,
            cause: DispatchWait::Other,
        });
        return out;
    }

    let active_tasks: Vec<&Task> = registry
        .tasks
        .iter()
        .filter(|task| task.is_active())
        .collect();
    if config.max_parallel > 0 && active_tasks.len() >= config.max_parallel {
        out.push(UnschedulableTask {
            id: "-".to_string(),
            reason: format!(
                "parallelism cap reached ({} active >= max_parallel {})",
                active_tasks.len(),
                config.max_parallel
            ),
            branch: None,
            cause: DispatchWait::Other,
        });
        return out;
    }

    let satisfied_ids = effective_dependency_ids(registry, config.external_merged_ids.iter());
    let mut active_by_tool: HashMap<String, usize> = HashMap::new();
    for task in active_tasks {
        if let Some(tool) = task.task_tool() {
            *active_by_tool.entry(tool.to_string()).or_insert(0) += 1;
        }
    }

    let tasks_by_id: HashMap<&str, &Task> = registry
        .tasks
        .iter()
        .filter(|task| !task.id.is_empty())
        .map(|task| (task.id.as_str(), task))
        .collect();

    // Root causes come first. Previously blocked tasks were skipped entirely,
    // leaving clients with dependency symptoms but no error code or explanation.
    let waits = super::wait_attribution::DecisionWaits::new(registry);
    for task in &registry.tasks {
        if task.workflow_state() == Some(crate::coordinator::WorkflowState::Blocked)
            || waits.is_owner(task)
        {
            let shared = waits.is_consumer(task);
            let reason = match waits.next_action(task) {
                Some(action) => format!(
                    "{}\n{action}",
                    blocked_task_reason(&waits.reported_task(task))
                ),
                None => blocked_task_reason(task),
            };
            out.push(UnschedulableTask {
                id: task.id.clone(),
                reason,
                branch: task.branch().map(ToString::to_string),
                cause: if shared || task.task_runtime.last_error_code.as_deref() == Some("E905") {
                    DispatchWait::BlockedDependency
                } else {
                    DispatchWait::BlockedRoot
                },
            });
        }
    }

    for task in &registry.tasks {
        if task.workflow_state() != Some(crate::coordinator::WorkflowState::Todo)
            || waits.is_owner(task)
        {
            continue;
        }
        let branch = task.branch().map(ToString::to_string);
        let push = |out: &mut Vec<UnschedulableTask>, reason: String| {
            out.push(UnschedulableTask {
                id: task.id.clone(),
                reason,
                branch: branch.clone(),
                cause: DispatchWait::Other,
            });
        };

        if detached_retry_exhausted(task, config.max_same_worktree_retries) {
            out.push(UnschedulableTask {
                id: task.id.clone(),
                reason: "Retry budget spent for the retained attempt".into(),
                branch: task.task_runtime.last_branch.clone(),
                cause: DispatchWait::BlockedRoot,
            });
            continue;
        }
        if task.has_worktree_attached()
            && resume_worktree_for(task, config.max_same_worktree_retries).is_none()
        {
            let retries = task.task_runtime.retries_count();
            let detail = if task.runtime_status() != crate::coordinator::RuntimeStatus::Failed {
                format!("runtime={}", task.runtime_status().as_str())
            } else if config.max_same_worktree_retries == 0 {
                "same-worktree resume disabled".to_string()
            } else if retries > config.max_same_worktree_retries {
                format!(
                    "retry budget spent ({}/{})",
                    retries, config.max_same_worktree_retries
                )
            } else {
                "no branch to resume".to_string()
            };
            out.push(UnschedulableTask {
                id: task.id.clone(),
                reason: format!("worktree attached, not resumable: {detail}"),
                branch,
                cause: if task.is_awaiting_same_worktree_retry() {
                    DispatchWait::BlockedRoot
                } else {
                    DispatchWait::Other
                },
            });
            continue;
        }
        if task.id.is_empty() {
            push(&mut out, "task has an empty id".to_string());
            continue;
        }
        let unmet: Vec<String> = task
            .dependency_ids()
            .iter()
            .filter(|dep| !satisfied_ids.contains(*dep))
            .cloned()
            .collect();
        if !unmet.is_empty() {
            if let Some(path) =
                dependency_paths(task, &tasks_by_id, &satisfied_ids, is_blocked_dependency).next()
            {
                let root_id = path.last().cloned().unwrap_or_default();
                let root_reason = tasks_by_id
                    .get(root_id)
                    .map(|root| blocked_task_reason(root))
                    .unwrap_or_else(|| "blocked".to_string());
                out.push(UnschedulableTask {
                    id: task.id.clone(),
                    reason: format!(
                        "depends on blocked task {root_id} via {}; root {root_id} is {root_reason}",
                        path.join(" -> ")
                    ),
                    branch: branch.clone(),
                    cause: DispatchWait::BlockedDependency,
                });
                continue;
            }
            if let Some(path) = dependency_paths(task, &tasks_by_id, &satisfied_ids, |root| {
                root.state == "todo"
                    && registry
                        .conflicting_locks(root)
                        .any(|(_, lock)| lock.retained_owner().is_some())
            })
            .next()
            {
                out.push(UnschedulableTask {
                    id: task.id.clone(),
                    reason: format!("waiting on a retained resource via {}", path.join(" -> ")),
                    branch,
                    cause: DispatchWait::BlockedDependency,
                });
                continue;
            }
            let approvals: Vec<_> = dependency_paths(
                task,
                &tasks_by_id,
                &satisfied_ids,
                Task::is_awaiting_approval,
            )
            .map(|path| path.join(" -> "))
            .collect();
            if !approvals.is_empty() {
                out.push(UnschedulableTask {
                    id: task.id.clone(),
                    reason: format!(
                        "waiting on human approval via {} (open Inbox > Approvals)",
                        approvals.join(", ")
                    ),
                    branch,
                    cause: DispatchWait::ApprovalDependency,
                });
                continue;
            }
            push(
                &mut out,
                format!("waiting on dependencies: {}", unmet.join(", ")),
            );
            continue;
        }
        let held: Vec<_> = registry.conflicting_locks(task).collect();
        if !held.is_empty() {
            let retained = held.iter().any(|(_, lock)| lock.retained_owner().is_some());
            let details = held
                .iter()
                .map(|(name, lock)| lock.describe(name))
                .collect::<Vec<_>>()
                .join(", ");
            let reason = format!("exclusive resources held: {details}");
            out.push(UnschedulableTask {
                id: task.id.clone(),
                reason: if retained {
                    format!("{} {reason}", crate::prd_queue::reporting::RESOURCE_WAIT)
                } else {
                    reason
                },
                branch,
                cause: if retained {
                    DispatchWait::BlockedRoot
                } else {
                    DispatchWait::Other
                },
            });
            continue;
        }
        if let Some((other, pattern)) = write_scope_holder(task, registry) {
            push(
                &mut out,
                format!("waits for {other}: both change {pattern}; overlapping tasks run one after the other"),
            );
            continue;
        }
        if is_task_delayed(task, &config.now) {
            let until = task
                .task_runtime
                .delayed_until
                .clone()
                .unwrap_or_else(|| "unknown".to_string());
            push(&mut out, format!("delayed until {}", until));
            continue;
        }
        if pick_tool(task, config, &active_by_tool).is_none() {
            push(
                &mut out,
                "no eligible tool (all candidates throttled, disabled, or at their parallel cap)"
                    .to_string(),
            );
            continue;
        }
    }

    out
}

pub(crate) fn unmet_dependency<'a>(task: &'a Task, satisfied: &HashSet<String>) -> Option<&'a str> {
    task.dependencies
        .iter()
        .find(|id| !satisfied.contains(*id))
        .map(String::as_str)
}

/// External delivery evidence only applies to IDs outside this PRD.
pub(crate) fn effective_dependency_ids<'a>(
    registry: &TaskRegistry,
    external: impl Iterator<Item = &'a String>,
) -> HashSet<String> {
    let mut satisfied = satisfied_dependency_ids(registry);
    let local: HashSet<_> = registry.tasks.iter().map(|t| &t.id).collect();
    let waiting: HashSet<_> = registry.queue_blocked_dependencies().collect();
    satisfied.extend(
        external
            .filter(|id| !local.contains(id) && !waiting.contains(id.as_str()))
            .cloned(),
    );
    // A downstream gate may still have a cached approval when an upstream
    // approval was withdrawn later in the same pass, in any PRD order.
    loop {
        let before = satisfied.len();
        for gate in registry.tasks.iter().filter(|t| t.is_human_approval_gate()) {
            if unmet_dependency(gate, &satisfied).is_some() {
                satisfied.remove(&gate.id);
            }
        }
        if satisfied.len() == before {
            return satisfied;
        }
    }
}

pub(crate) fn satisfied_dependency_ids(registry: &TaskRegistry) -> HashSet<String> {
    registry
        .tasks
        .iter()
        .filter(|task| task.satisfies_dependants())
        .map(|task| task.id.clone())
        .collect()
}

fn clear_dependency_diagnostic(runtime: &mut crate::coordinator::model::TaskRuntime) {
    runtime.last_error = None;
    runtime.clear_last_error_details();
    runtime.extra.remove("blocked_dependency_path");
    crate::coordinator::decisions::clear_inherited_refresh(runtime);
}

/// Materialize durable external and transitive dependency blocks.
///
/// This keeps a blocked subtree from returning to the dispatcher on the next
/// run. Blocks created here are reversible: once the root gate is accepted or
/// an external declaration is resolved, propagated dependants return to
/// `todo` and can be selected normally.
pub fn reconcile_task_blocks(registry: &mut TaskRegistry, now: &str) -> Vec<String> {
    reconcile_blocks(registry, now, None)
}

/// Inspect the entire graph, but update only the edited root and its transitive dependants.
pub(crate) fn reconcile_after_edit(registry: &mut TaskRegistry, id: &str, now: &str) {
    let mut affected = HashSet::from([id.to_owned()]);
    loop {
        let before = affected.len();
        for task in &registry.tasks {
            if task.dependencies.iter().any(|dep| affected.contains(dep)) {
                affected.insert(task.id.clone());
            }
        }
        if affected.len() == before {
            break;
        }
    }
    reconcile_blocks(registry, now, Some(&affected));
}

fn reconcile_blocks(
    registry: &mut TaskRegistry,
    now: &str,
    affected: Option<&HashSet<String>>,
) -> Vec<String> {
    let mut changed = BTreeSet::new();
    let external: Vec<_> = registry
        .queue_blocked_dependencies()
        .map(|id| Task {
            id: id.into(),
            state: "blocked".into(),
            ..Task::default()
        })
        .collect();
    loop {
        let snapshot = registry.clone();
        let tasks_by_id: HashMap<&str, &Task> = snapshot
            .tasks
            .iter()
            .chain(&external)
            .filter(|task| !task.id.is_empty())
            .map(|task| (task.id.as_str(), task))
            .collect();
        let satisfied_ids = satisfied_dependency_ids(&snapshot);
        let mut pass_changed = false;

        for task in &mut registry.tasks {
            if task.manual_review_held() {
                continue;
            }
            if affected.is_some_and(|ids| !ids.contains(&task.id)) {
                continue;
            }
            let propagated = task.task_runtime.last_error_code.as_deref() == Some("E905");
            let external_block = task
                .blocked_on_external
                .as_ref()
                .filter(|_| !task.external_block_is_cleared())
                .cloned();
            if let Some(block) = external_block {
                if task.workflow_state() == Some(crate::coordinator::WorkflowState::Todo)
                    || (propagated
                        && task.workflow_state()
                            == Some(crate::coordinator::WorkflowState::Blocked))
                {
                    if propagated {
                        clear_dependency_diagnostic(task.ensure_runtime());
                    }
                    task.set_workflow_state(crate::coordinator::WorkflowState::Blocked);
                    let detail = format!(
                        "External condition is not met: {} Clears when: {}{}",
                        block.reason,
                        block.clears_when,
                        block
                            .tracking_id
                            .as_deref()
                            .map(|id| format!(" (tracking: {id})"))
                            .unwrap_or_default()
                    );
                    let runtime = task.ensure_runtime();
                    runtime.set_status(crate::coordinator::RuntimeStatus::Failed);
                    runtime.set_last_error_details("E904", "external_precondition", &detail);
                    runtime.last_error = Some(detail);
                    task.touch_state_changed(now);
                    changed.insert(task.id.clone());
                    pass_changed = true;
                }
                continue;
            }

            let path = tasks_by_id.get(task.id.as_str()).and_then(|snapshot_task| {
                dependency_paths(snapshot_task, &tasks_by_id, &satisfied_ids, |candidate| {
                    is_blocked_dependency(candidate)
                        && candidate.task_runtime.last_error_code.as_deref() != Some("E905")
                })
                .next()
            });
            if let Some(path) = path {
                if task.workflow_state() == Some(crate::coordinator::WorkflowState::Todo)
                    || propagated
                {
                    let root_id = path.last().cloned().unwrap_or_default();
                    let root_reason = tasks_by_id
                        .get(root_id)
                        .map(|root| blocked_task_reason(root))
                        .unwrap_or_else(|| "blocked".to_string());
                    let detail = format!(
                        "Dependency chain is blocked via {}; root {} is {}",
                        path.join(" -> "),
                        root_id,
                        root_reason
                    );
                    if propagated
                        && task.task_runtime.last_error_message.as_deref() == Some(detail.as_str())
                        && task.task_runtime.last_error.as_deref() == Some(detail.as_str())
                        && task.task_runtime.extra.get("blocked_dependency_path")
                            == Some(&serde_json::json!(path))
                    {
                        continue;
                    }
                    task.set_workflow_state(crate::coordinator::WorkflowState::Blocked);
                    let runtime = task.ensure_runtime();
                    runtime.set_status(crate::coordinator::RuntimeStatus::Failed);
                    runtime.clear_last_error_details();
                    runtime.set_last_error_details("E905", "dependency", &detail);
                    runtime.last_error = Some(detail);
                    runtime.extra.insert(
                        "blocked_dependency_path".to_string(),
                        serde_json::json!(path),
                    );
                    task.touch_state_changed(now);
                    changed.insert(task.id.clone());
                    pass_changed = true;
                }
            } else if propagated
                && task.workflow_state() == Some(crate::coordinator::WorkflowState::Blocked)
            {
                task.set_workflow_state(crate::coordinator::WorkflowState::Todo);
                let runtime = task.ensure_runtime();
                runtime.set_status(crate::coordinator::RuntimeStatus::Idle);
                clear_dependency_diagnostic(runtime);
                task.touch_state_changed(now);
                changed.insert(task.id.clone());
                pass_changed = true;
            } else if task.task_runtime.last_error_code.as_deref() == Some("E904")
                && task.task_runtime.last_error_origin.as_deref() == Some("external_precondition")
                && task.workflow_state() == Some(crate::coordinator::WorkflowState::Blocked)
            {
                task.set_workflow_state(crate::coordinator::WorkflowState::Todo);
                let runtime = task.ensure_runtime();
                runtime.set_status(crate::coordinator::RuntimeStatus::Idle);
                runtime.last_error = None;
                runtime.last_error_code = None;
                runtime.last_error_origin = None;
                runtime.last_error_message = None;
                task.touch_state_changed(now);
                changed.insert(task.id.clone());
                pass_changed = true;
            }
        }
        if !pass_changed {
            break;
        }
    }
    changed.into_iter().collect()
}

fn allowed_paths(task: &Task) -> Vec<&str> {
    task.extra
        .get("change_scope")
        .and_then(|s| s.get("allowed_paths"))
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(|p| p.trim().trim_start_matches("./"))
                .filter(|p| !p.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Glob prefixes that can name a common file.
fn scopes_overlap(a: &str, b: &str) -> bool {
    let stem = |p: &str| {
        p.split(['*', '?', '['])
            .next()
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_string()
    };
    let (a, b) = (stem(a), stem(b));
    a.is_empty()
        || b.is_empty()
        || a == b
        || a.starts_with(&format!("{b}/"))
        || b.starts_with(&format!("{a}/"))
}

/// Another task that may change the same files as `task` and has not
/// delivered yet: tasks with overlapping declared `change_scope.allowed_paths`
/// run one after the other instead of producing conflicting work.
///
/// A task that already holds retained work waits only for running tasks;
/// a fresh task also waits for parked retained work, so two parked tasks
/// never wait for each other. Tasks without declared paths are unaffected.
fn write_scope_holder(task: &Task, registry: &TaskRegistry) -> Option<(String, String)> {
    let mine = allowed_paths(task);
    if mine.is_empty() {
        return None;
    }
    let fresh = !task.has_worktree_attached();
    registry.tasks.iter().find_map(|other| {
        if other.id == task.id || other.id.is_empty() {
            return None;
        }
        let running = matches!(
            other.state.as_str(),
            "claimed"
                | "in_progress"
                | "testing"
                | "reviewing"
                | "pr_open"
                | "changes_requested"
                | "queued"
        );
        let parked =
            matches!(other.state.as_str(), "todo" | "blocked") && other.has_worktree_attached();
        if !(running || (fresh && parked)) {
            return None;
        }
        let theirs = allowed_paths(other);
        mine.iter().find_map(|a| {
            theirs.iter().find(|b| scopes_overlap(a, b)).map(|b| {
                (
                    other.id.clone(),
                    if a.len() >= b.len() {
                        a.to_string()
                    } else {
                        b.to_string()
                    },
                )
            })
        })
    })
}

/// Returns `(tool_id, is_fallback)`. `is_fallback` is `true` when the
/// selected tool differs from the highest-priority candidate due to
/// throttle filtering (RL-ROUTE-005).
fn pick_tool(
    task: &Task,
    config: &TaskSelectorConfig,
    active_by_tool: &HashMap<String, usize>,
) -> Option<(String, bool)> {
    let preference = preference_list(task, config);
    let fallback = fallback_pool(task, config, &preference);

    let mut combined = Vec::new();
    combined.extend(preference.iter().cloned());
    combined.extend(fallback);

    let mut uniq = Vec::new();
    let mut seen = HashSet::new();
    for tool in combined {
        if seen.insert(tool.clone()) {
            uniq.push(tool);
        }
    }

    let enabled_set: Option<HashSet<String>> = if config.enabled_tools.is_empty() {
        None
    } else {
        Some(config.enabled_tools.iter().cloned().collect())
    };

    let pref_rank: BTreeMap<String, usize> = preference
        .iter()
        .enumerate()
        .map(|(index, tool)| (tool.clone(), index))
        .collect();

    let mut candidates: Vec<(usize, usize, String)> = Vec::new();
    for tool in uniq {
        if let Some(enabled) = &enabled_set {
            if !enabled.contains(&tool) {
                continue;
            }
        }
        if let Some(capacity) = config.max_parallel_per_tool.get(&tool) {
            let current = *active_by_tool.get(&tool).unwrap_or(&0);
            if current >= *capacity {
                continue;
            }
        }
        let rank = *pref_rank.get(&tool).unwrap_or(&999);
        let load = *active_by_tool.get(&tool).unwrap_or(&0);
        candidates.push((rank, load, tool));
    }

    candidates.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));

    // Identify the primary (highest-priority) tool before throttle filtering.
    let primary_tool = candidates.first().map(|(_, _, tool)| tool.clone());

    // RL-ROUTE-005: throttle filtering — skip throttled tools and fall back
    // to the next available one.
    //
    // For review/fix phases the task is mid-flight and normally must not
    // switch tools (idempotency guard).  However, when the task's *own*
    // tool is throttled (e.g. E602 quota exhaustion), a replacement tool
    // continues in the attached worktree with its existing edits intact.
    let in_mid_flight_phase = matches!(
        task.task_runtime.current_phase.as_deref(),
        Some("review") | Some("fix")
    );
    let throttled = |tool: &str| {
        is_tool_throttled(&config.throttle_registry, tool, &config.now)
            || config
                .quota_keys
                .get(&task.id)
                .and_then(|keys| keys.get(tool))
                .is_some_and(|key| is_tool_throttled(&config.throttle_registry, key, &config.now))
    };
    let own_tool_throttled = task.tool.as_deref().map(throttled).unwrap_or(false);
    let apply_throttle_filter = config.rate_limit_fallback_enabled
        && !config.throttle_registry.is_empty()
        && (!in_mid_flight_phase || own_tool_throttled);

    let selected = if apply_throttle_filter {
        candidates
            .into_iter()
            .find(|(_, _, tool)| !throttled(tool))
            .map(|(_, _, tool)| tool)
    } else {
        candidates.into_iter().next().map(|(_, _, tool)| tool)
    };

    let is_fallback = selected.is_some() && selected != primary_tool;
    selected.map(|tool| (tool, is_fallback))
}

fn preference_list(task: &Task, config: &TaskSelectorConfig) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(category) = task.category() {
        if let Some(tools) = config.tool_specializations.get(category) {
            out.extend(tools.iter().cloned());
        }
    }
    if out.is_empty() {
        if let Some(task_tool) = task.task_tool() {
            out.push(task_tool.to_string());
        } else if !config.tool_priority.is_empty() {
            out.extend(config.tool_priority.iter().cloned());
        }
    }
    dedup_and_clean(out)
}

fn fallback_pool(task: &Task, config: &TaskSelectorConfig, preference: &[String]) -> Vec<String> {
    if !config.enabled_tools.is_empty() {
        return config.enabled_tools.clone();
    }

    let mut out = Vec::new();
    out.extend(preference.iter().cloned());
    out.extend(config.tool_priority.iter().cloned());
    if let Some(task_tool) = task.task_tool() {
        out.push(task_tool.to_string());
    }
    out.push(config.default_tool.clone());

    let mut specialization_tools = BTreeSet::new();
    for tools in config.tool_specializations.values() {
        for tool in tools {
            specialization_tools.insert(tool.clone());
        }
    }
    out.extend(specialization_tools);

    dedup_and_clean(out)
}

fn dedup_and_clean(values: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for value in values {
        let trimmed = value.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.clone()) {
            out.push(trimmed);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn per_tool_limit_only_restricts_global_capacity_when_configured() {
        let registry = json!({"tasks": [
            {"id":"ACTIVE","state":"in_progress","tool":"tool-a"},
            {"id":"NEXT","state":"todo","tool":"tool-a"}
        ]});
        for (cap, ready) in [
            (None, true),
            (Some(0), false),
            (Some(1), false),
            (Some(2), true),
        ] {
            let config = TaskSelectorConfig {
                default_tool: "tool-a".into(),
                max_parallel: 3,
                max_parallel_per_tool: cap.map(|n| ("tool-a".into(), n)).into_iter().collect(),
                ..Default::default()
            };
            assert_eq!(
                select_next_ready_task(&registry, &config).is_some(),
                ready,
                "cap {cap:?}"
            );
        }
    }

    #[test]
    fn testing_and_reviewing_keep_capacity_and_worktrees_reserved() {
        for phase in ["testing", "reviewing"] {
            let registry = json!({"tasks":[
                {"id":"VALIDATING","state":phase,"tool":"codex","worktree":{"worktree_path":"/wt/validation"}},
                {"id":"NEXT","state":"todo","tool":"codex"}
            ]});
            let config = TaskSelectorConfig {
                default_tool: "codex".into(),
                default_base_branch: "main".into(),
                max_parallel: 1,
                ..Default::default()
            };
            assert!(
                select_next_ready_task(&registry, &config).is_none(),
                "{phase} occupies the configured capacity"
            );
            let typed = TaskRegistry::from_value(&registry).unwrap();
            assert!(typed
                .active_task_worktree_paths()
                .contains("/wt/validation"));
            assert!(!typed.can_reuse_worktree_slot("/wt/validation"));
        }
    }

    #[test]
    fn picks_highest_priority_ready_task() {
        let registry = json!({
          "tasks": [
            {"id":"B","title":"B","state":"todo","priority":"2","dependencies":[],"exclusive_resources":[]},
            {"id":"A","title":"A","state":"todo","priority":"1","dependencies":[],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        let cfg = TaskSelectorConfig {
            default_tool: "codex".into(),
            default_base_branch: "master".into(),
            max_parallel: 3,
            ..TaskSelectorConfig::default()
        };
        let selected = select_next_ready_task(&registry, &cfg).expect("selected task");
        assert_eq!(selected.id, "A");
    }

    #[test]
    fn external_merged_ids_satisfy_cross_lot_dependency() {
        // The dep "PRIOR-LOT-001" is not in the current registry (it was
        // delivered by an earlier PRD lot and lives only as a commit on the
        // reference branch). With external_merged_ids populated from the
        // commit-trailer scan, the task must still dispatch.
        let registry = json!({
          "tasks": [
            {"id":"CURRENT","title":"current","state":"todo","priority":"1","dependencies":["PRIOR-LOT-001"],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        let cfg = TaskSelectorConfig {
            default_tool: "codex".into(),
            default_base_branch: "master".into(),
            max_parallel: 3,
            external_merged_ids: ["PRIOR-LOT-001".to_string()].into_iter().collect(),
            ..TaskSelectorConfig::default()
        };
        let selected = select_next_ready_task(&registry, &cfg).expect("selected task");
        assert_eq!(selected.id, "CURRENT");
    }

    #[test]
    fn historic_delivery_does_not_override_a_local_waiting_approval() {
        let registry = TaskRegistry::from_value(&serde_json::json!({"tasks":[
            {"id":"GATE","state":"waiting_approval","gate":{"kind":"human_approval"}},
            {"id":"CURRENT","state":"todo","tool":"codex","dependencies":["GATE"]}
        ]}))
        .unwrap();
        let config = TaskSelectorConfig {
            external_merged_ids: ["GATE".to_owned()].into_iter().collect(),
            ..Default::default()
        };
        assert!(
            !effective_dependency_ids(&registry, config.external_merged_ids.iter())
                .contains("GATE")
        );
        assert!(select_next_ready_task_typed(&registry, &config).is_none());
    }

    #[test]
    fn external_merged_ids_empty_still_blocks_unmet_dependency() {
        // Without external_merged_ids, a dep absent from the registry must
        // continue to block dispatch — the new feature is additive, not a
        // loosening of dependency semantics.
        let registry = json!({
          "tasks": [
            {"id":"CURRENT","title":"current","state":"todo","priority":"1","dependencies":["PRIOR-LOT-001"],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        let cfg = TaskSelectorConfig {
            default_tool: "codex".into(),
            default_base_branch: "master".into(),
            max_parallel: 3,
            ..TaskSelectorConfig::default()
        };
        assert!(select_next_ready_task(&registry, &cfg).is_none());
    }

    #[test]
    fn respects_dependencies_and_resource_locks() {
        let registry = json!({
          "tasks": [
            {"id":"DEP","title":"dep","state":"todo","priority":"1","dependencies":["X"],"exclusive_resources":[]},
            {"id":"OK","title":"ok","state":"todo","priority":"2","dependencies":[],"exclusive_resources":["res-a"]},
            {"id":"X","title":"x","state":"merged","priority":"1","dependencies":[],"exclusive_resources":[]}
          ],
          "resource_locks": {
            "res-a": {"task_id":"OTHER"}
          }
        });
        let cfg = TaskSelectorConfig {
            default_tool: "codex".into(),
            default_base_branch: "master".into(),
            max_parallel: 3,
            ..TaskSelectorConfig::default()
        };
        let selected = select_next_ready_task(&registry, &cfg).expect("selected task");
        assert_eq!(selected.id, "DEP");
    }

    #[test]
    fn active_priority_zero_blocks_new_dispatch() {
        let registry = json!({
          "tasks": [
            {"id":"P0","title":"p0","state":"claimed","priority":"0","dependencies":[],"exclusive_resources":[]},
            {"id":"A","title":"a","state":"todo","priority":"1","dependencies":[],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        let cfg = TaskSelectorConfig {
            default_tool: "codex".into(),
            default_base_branch: "master".into(),
            max_parallel: 3,
            ..TaskSelectorConfig::default()
        };
        assert_eq!(
            dispatch_block_reason(&registry, &cfg),
            Some(DispatchBlockReason::ActivePriorityZero {
                task_id: "P0".into()
            })
        );
        assert_eq!(select_next_ready_task(&registry, &cfg), None);
    }

    #[test]
    fn ready_priority_zero_waits_for_exclusive_slot() {
        let registry = json!({
          "tasks": [
            {"id":"RUN","title":"run","state":"claimed","priority":"2","dependencies":[],"exclusive_resources":[]},
            {"id":"P0","title":"p0","state":"todo","priority":"0","dependencies":[],"exclusive_resources":[]},
            {"id":"LATER","title":"later","state":"todo","priority":"1","dependencies":[],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        let cfg = TaskSelectorConfig {
            default_tool: "codex".into(),
            default_base_branch: "master".into(),
            max_parallel: 3,
            ..TaskSelectorConfig::default()
        };
        assert_eq!(
            dispatch_block_reason(&registry, &cfg),
            Some(DispatchBlockReason::ReadyPriorityZeroBlocked {
                task_id: "P0".into()
            })
        );
        assert_eq!(select_next_ready_task(&registry, &cfg), None);
    }

    #[test]
    fn tasks_changing_the_same_paths_run_one_after_the_other() {
        let cfg = TaskSelectorConfig {
            default_tool: "codex".into(),
            default_base_branch: "main".into(),
            max_parallel: 3,
            ..TaskSelectorConfig::default()
        };
        let scope = |p: &str| json!({"allowed_paths": [p]});
        let registry = |a_state: &str, a_worktree: bool| {
            let mut a = json!({"id":"AUTH-001","title":"a","state":a_state,"priority":"1","dependencies":[],"exclusive_resources":[],"change_scope":scope("apps/mobile/src/auth/**")});
            if a_worktree {
                a["worktree"] = json!({"worktree_path":"/wt/1","branch":"ai/a"});
            }
            json!({"tasks":[
                a,
                {"id":"AUTH-002","title":"b","state":"todo","priority":"1","dependencies":[],"exclusive_resources":[],"change_scope":scope("apps/mobile/src/auth/recovery.ts")},
                {"id":"OTHER","title":"c","state":"todo","priority":"2","dependencies":[],"exclusive_resources":[],"change_scope":scope("apps/web/**")},
                {"id":"UNDECLARED","title":"d","state":"todo","priority":"3","dependencies":[],"exclusive_resources":[]}
            ],"resource_locks":{}})
        };
        // AUTH-001 running: AUTH-002 waits, unrelated and undeclared tasks run.
        let running = registry("in_progress", true);
        assert_eq!(select_next_ready_task(&running, &cfg).unwrap().id, "OTHER");
        let typed = TaskRegistry::from_value(&running).unwrap();
        let waiting = diagnose_unschedulable_tasks(&typed, &cfg);
        let reason = waiting
            .iter()
            .find(|t| t.id == "AUTH-002")
            .map(|t| t.reason.clone())
            .unwrap_or_default();
        assert!(reason.contains("waits for AUTH-001"), "{reason}");
        // AUTH-001 parked with retained work: a fresh overlapping task still waits.
        let parked = registry("blocked", true);
        assert_eq!(select_next_ready_task(&parked, &cfg).unwrap().id, "OTHER");
        // AUTH-001 merged: AUTH-002 is free.
        let merged = registry("merged", false);
        assert_eq!(
            select_next_ready_task(&merged, &cfg).unwrap().id,
            "AUTH-002"
        );
    }

    #[test]
    fn two_parked_overlapping_tasks_never_wait_for_each_other() {
        let task = |id: &str, state: &str| {
            serde_json::from_value::<Task>(json!({"id":id,"state":state,"change_scope":{"allowed_paths":["src/**"]},"worktree":{"worktree_path":format!("/wt/{id}"),"branch":format!("ai/{id}")}})).unwrap()
        };
        let registry = TaskRegistry {
            tasks: vec![task("A", "todo"), task("B", "blocked")],
            ..Default::default()
        };
        assert!(write_scope_holder(&registry.tasks[0], &registry).is_none());
        assert!(write_scope_holder(&registry.tasks[1], &registry).is_none());
        assert!(scopes_overlap("src/**", "src/a.ts"));
        assert!(!scopes_overlap("src/auth/**", "src/authz/**"));
    }

    // ── RL-DISPATCH-004: delayed_until filtering ──────────────────────

    fn cfg_with_now(now: &str) -> TaskSelectorConfig {
        TaskSelectorConfig {
            default_tool: "worker".into(),
            default_base_branch: "main".into(),
            max_parallel: 3,
            now: now.to_string(),
            ..TaskSelectorConfig::default()
        }
    }

    #[test]
    fn delayed_p0_reserves_exclusive_dispatch_only_when_its_delay_expires() {
        let mut registry = json!({"tasks": [
            {"id":"RUN", "state":"claimed", "priority":"2"},
            {"id":"FREE", "state":"todo", "priority":"1"},
            {"id":"P0", "state":"todo", "priority":"0",
             "task_runtime":{"delayed_until":"2026-03-18T12:05:00Z"}}
        ]});
        let before = cfg_with_now("2026-03-18T12:04:59Z");
        assert_eq!(dispatch_block_reason(&registry, &before), None);
        assert_eq!(
            select_next_ready_task(&registry, &before).unwrap().id,
            "FREE"
        );

        let due = cfg_with_now("2026-03-18T12:05:00Z");
        assert_eq!(
            dispatch_block_reason(&registry, &due),
            Some(DispatchBlockReason::ReadyPriorityZeroBlocked {
                task_id: "P0".into()
            })
        );
        assert!(select_next_ready_task(&registry, &due).is_none());

        registry["tasks"][0]["state"] = json!("merged");
        assert_eq!(select_next_ready_task(&registry, &due).unwrap().id, "P0");
    }

    #[test]
    fn task_with_future_delayed_until_is_skipped() {
        let registry = json!({
          "tasks": [
            {
              "id": "DELAYED",
              "title": "rate-limited task",
              "state": "todo",
              "priority": "1",
              "dependencies": [],
              "exclusive_resources": [],
              "task_runtime": { "delayed_until": "2026-03-18T12:05:00Z" }
            }
          ],
          "resource_locks": {}
        });
        let cfg = cfg_with_now("2026-03-18T12:00:00Z");
        assert_eq!(
            select_next_ready_task(&registry, &cfg),
            None,
            "delayed task must not be selected before delayed_until"
        );
    }

    #[test]
    fn task_with_past_delayed_until_is_eligible() {
        let registry = json!({
          "tasks": [
            {
              "id": "READY",
              "title": "previously rate-limited",
              "state": "todo",
              "priority": "1",
              "dependencies": [],
              "exclusive_resources": [],
              "task_runtime": { "delayed_until": "2026-03-18T11:55:00Z" }
            }
          ],
          "resource_locks": {}
        });
        let cfg = cfg_with_now("2026-03-18T12:00:00Z");
        let selected =
            select_next_ready_task(&registry, &cfg).expect("should select eligible task");
        assert_eq!(selected.id, "READY");
    }

    #[test]
    fn task_without_delayed_until_is_always_eligible() {
        let registry = json!({
          "tasks": [
            {
              "id": "NODLY",
              "title": "no delay",
              "state": "todo",
              "priority": "1",
              "dependencies": [],
              "exclusive_resources": []
            }
          ],
          "resource_locks": {}
        });
        let cfg = cfg_with_now("2026-03-18T12:00:00Z");
        let selected =
            select_next_ready_task(&registry, &cfg).expect("should select undelayed task");
        assert_eq!(selected.id, "NODLY");
    }

    #[test]
    fn delayed_task_skipped_but_undelayed_sibling_selected() {
        let registry = json!({
          "tasks": [
            {
              "id": "DELAYED",
              "title": "delayed",
              "state": "todo",
              "priority": "1",
              "dependencies": [],
              "exclusive_resources": [],
              "task_runtime": { "delayed_until": "2026-03-18T12:30:00Z" }
            },
            {
              "id": "FREE",
              "title": "free",
              "state": "todo",
              "priority": "1",
              "dependencies": [],
              "exclusive_resources": []
            }
          ],
          "resource_locks": {}
        });
        let cfg = cfg_with_now("2026-03-18T12:00:00Z");
        let selected =
            select_next_ready_task(&registry, &cfg).expect("should select non-delayed task");
        assert_eq!(selected.id, "FREE");
    }

    #[test]
    fn empty_now_disables_delay_filter() {
        // When config.now is empty, is_task_delayed always returns false.
        let registry = json!({
          "tasks": [
            {
              "id": "T1",
              "title": "t1",
              "state": "todo",
              "priority": "1",
              "dependencies": [],
              "exclusive_resources": [],
              "task_runtime": { "delayed_until": "9999-12-31T23:59:59Z" }
            }
          ],
          "resource_locks": {}
        });
        let cfg = cfg_with_now(""); // empty disables filter
        let selected =
            select_next_ready_task(&registry, &cfg).expect("filter disabled → task selected");
        assert_eq!(selected.id, "T1");
    }

    #[test]
    fn non_priority_zero_tasks_can_still_dispatch_in_parallel() {
        let registry = json!({
          "tasks": [
            {"id":"RUN","title":"run","state":"claimed","priority":"2","dependencies":[],"exclusive_resources":[]},
            {"id":"NEXT","title":"next","state":"todo","priority":"1","dependencies":[],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        let cfg = TaskSelectorConfig {
            default_tool: "codex".into(),
            default_base_branch: "master".into(),
            max_parallel: 3,
            ..TaskSelectorConfig::default()
        };
        assert_eq!(dispatch_block_reason(&registry, &cfg), None);
        let selected = select_next_ready_task(&registry, &cfg).expect("selected task");
        assert_eq!(selected.id, "NEXT");
    }

    // ── RL-ROUTE-005: tool throttle fallback routing ──────────────────

    fn throttle_registry_for(tool: &str, throttled_until_epoch: u64) -> ToolThrottleRegistry {
        let mut reg = ToolThrottleRegistry::default();
        reg.insert(
            tool.to_string(),
            crate::coordinator::rate_limit::ToolThrottleState {
                tool_id: tool.to_string(),
                throttled_until: throttled_until_epoch,
                consecutive_429_count: 1,
                backoff_seconds: 30,
                last_rate_limit_info: None,
            },
        );
        reg
    }

    fn epoch_far_future() -> u64 {
        // 2099-01-01T00:00:00Z
        4_070_908_800
    }

    #[test]
    fn throttled_primary_tool_falls_back_to_next_priority() {
        let registry = json!({
          "tasks": [
            {"id":"T1","title":"t1","state":"todo","priority":"1","dependencies":[],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        let cfg = TaskSelectorConfig {
            default_tool: "fallback".into(),
            default_base_branch: "main".into(),
            max_parallel: 3,
            tool_priority: vec!["primary".into(), "fallback".into()],
            enabled_tools: vec!["primary".into(), "fallback".into()],
            throttle_registry: throttle_registry_for("primary", epoch_far_future()),
            rate_limit_fallback_enabled: true,
            now: "2026-03-18T12:00:00Z".into(),
            ..TaskSelectorConfig::default()
        };
        let selected = select_next_ready_task(&registry, &cfg).expect("fallback tool selected");
        assert_eq!(selected.tool, "fallback");
        assert!(selected.is_fallback, "is_fallback must be true");
    }

    #[test]
    fn expired_throttle_does_not_trigger_fallback() {
        let registry = json!({
          "tasks": [
            {"id":"T1","title":"t1","state":"todo","priority":"1","dependencies":[],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        // throttled_until is in the past (epoch 1)
        let cfg = TaskSelectorConfig {
            default_tool: "primary".into(),
            default_base_branch: "main".into(),
            max_parallel: 3,
            tool_priority: vec!["primary".into(), "fallback".into()],
            enabled_tools: vec!["primary".into(), "fallback".into()],
            throttle_registry: throttle_registry_for("primary", 1),
            rate_limit_fallback_enabled: true,
            now: "2026-03-18T12:00:00Z".into(),
            ..TaskSelectorConfig::default()
        };
        let selected =
            select_next_ready_task(&registry, &cfg).expect("primary selected after expiry");
        assert_eq!(selected.tool, "primary");
        assert!(
            !selected.is_fallback,
            "is_fallback must be false when throttle expired"
        );
    }

    #[test]
    fn fallback_disabled_by_config_uses_primary_even_when_throttled() {
        let registry = json!({
          "tasks": [
            {"id":"T1","title":"t1","state":"todo","priority":"1","dependencies":[],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        let cfg = TaskSelectorConfig {
            default_tool: "fallback".into(),
            default_base_branch: "main".into(),
            max_parallel: 3,
            tool_priority: vec!["primary".into(), "fallback".into()],
            enabled_tools: vec!["primary".into(), "fallback".into()],
            throttle_registry: throttle_registry_for("primary", epoch_far_future()),
            rate_limit_fallback_enabled: false, // disabled
            now: "2026-03-18T12:00:00Z".into(),
            ..TaskSelectorConfig::default()
        };
        let selected =
            select_next_ready_task(&registry, &cfg).expect("primary selected (fallback disabled)");
        assert_eq!(selected.tool, "primary");
        assert!(!selected.is_fallback);
    }

    #[test]
    fn review_phase_task_does_not_fall_back() {
        let registry = json!({
          "tasks": [
            {
              "id": "T1",
              "title": "t1",
              "state": "todo",
              "priority": "1",
              "dependencies": [],
              "exclusive_resources": [],
              "task_runtime": { "current_phase": "review" }
            }
          ],
          "resource_locks": {}
        });
        let cfg = TaskSelectorConfig {
            default_tool: "fallback".into(),
            default_base_branch: "main".into(),
            max_parallel: 3,
            tool_priority: vec!["primary".into(), "fallback".into()],
            enabled_tools: vec!["primary".into(), "fallback".into()],
            throttle_registry: throttle_registry_for("primary", epoch_far_future()),
            rate_limit_fallback_enabled: true,
            now: "2026-03-18T12:00:00Z".into(),
            ..TaskSelectorConfig::default()
        };
        let selected =
            select_next_ready_task(&registry, &cfg).expect("primary selected (review phase)");
        assert_eq!(selected.tool, "primary");
        assert!(!selected.is_fallback, "review phase must not fall back");
    }

    #[test]
    fn fix_phase_task_does_not_fall_back() {
        let registry = json!({
          "tasks": [
            {
              "id": "T1",
              "title": "t1",
              "state": "todo",
              "priority": "1",
              "dependencies": [],
              "exclusive_resources": [],
              "task_runtime": { "current_phase": "fix" }
            }
          ],
          "resource_locks": {}
        });
        let cfg = TaskSelectorConfig {
            default_tool: "fallback".into(),
            default_base_branch: "main".into(),
            max_parallel: 3,
            tool_priority: vec!["primary".into(), "fallback".into()],
            enabled_tools: vec!["primary".into(), "fallback".into()],
            throttle_registry: throttle_registry_for("primary", epoch_far_future()),
            rate_limit_fallback_enabled: true,
            now: "2026-03-18T12:00:00Z".into(),
            ..TaskSelectorConfig::default()
        };
        let selected =
            select_next_ready_task(&registry, &cfg).expect("primary selected (fix phase)");
        assert_eq!(selected.tool, "primary");
        assert!(!selected.is_fallback, "fix phase must not fall back");
    }

    #[test]
    fn unthrottled_task_has_is_fallback_false() {
        let registry = json!({
          "tasks": [
            {"id":"T1","title":"t1","state":"todo","priority":"1","dependencies":[],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        let cfg = TaskSelectorConfig {
            default_tool: "primary".into(),
            default_base_branch: "main".into(),
            max_parallel: 3,
            tool_priority: vec!["primary".into()],
            enabled_tools: vec!["primary".into()],
            throttle_registry: ToolThrottleRegistry::default(),
            rate_limit_fallback_enabled: true,
            now: "2026-03-18T12:00:00Z".into(),
            ..TaskSelectorConfig::default()
        };
        let selected = select_next_ready_task(&registry, &cfg).expect("primary selected");
        assert_eq!(selected.tool, "primary");
        assert!(!selected.is_fallback);
    }

    // ── Same-worktree retry ────────────────────────────────────────────────
    //
    // A tool that commits work and then reports `error_with_changes` is
    // requeued to `todo` with its worktree deliberately kept. Before this was
    // handled, the selector's blanket "skip todo tasks with a worktree" rule
    // made those tasks permanently unschedulable: not active, not blocked, so
    // no recovery sweep reclaimed them either, and the run died with a
    // "made no progress" error while committed work sat stranded on a branch.

    fn parked_registry(retries: i64) -> serde_json::Value {
        json!({
          "tasks": [
            {
              "id":"T-PARKED","title":"parked","state":"todo","priority":"1",
              "dependencies":[],"exclusive_resources":[],
              "worktree":{
                "worktree_path":"/repo/.macc/worktree/worker-01",
                "branch":"ai/codex/worker-01-2026",
                "base_branch":"main",
                "last_commit":"abc123"
              },
              "task_runtime":{"status":"failed","retries":retries}
            }
          ],
          "resource_locks": {}
        })
    }

    fn parked_cfg(max_same_worktree_retries: usize) -> TaskSelectorConfig {
        TaskSelectorConfig {
            default_tool: "codex".into(),
            default_base_branch: "main".into(),
            max_parallel: 3,
            tool_priority: vec!["codex".into()],
            enabled_tools: vec!["codex".into()],
            max_same_worktree_retries,
            ..TaskSelectorConfig::default()
        }
    }

    #[test]
    fn parked_task_is_selected_and_resumes_its_own_worktree() {
        let selected = select_next_ready_task(&parked_registry(1), &parked_cfg(2))
            .expect("a task parked for same-worktree retry must be dispatchable");
        assert_eq!(selected.id, "T-PARKED");
        let resume = selected
            .resume_worktree
            .expect("dispatch must be told to resume the attached worktree");
        assert_eq!(resume.path, "/repo/.macc/worktree/worker-01");
        assert_eq!(resume.branch, "ai/codex/worker-01-2026");
    }

    #[test]
    fn parked_task_stops_being_selected_once_attempts_are_exhausted() {
        // retries (2) exceeds the budget (1) -> no longer eligible, so a task
        // that keeps failing cannot spin the dispatcher forever.
        assert!(select_next_ready_task(&parked_registry(2), &parked_cfg(1)).is_none());
    }

    #[test]
    fn detached_partial_attempt_cannot_bypass_the_worker_budget() {
        let mut reg = parked_registry(2);
        reg["tasks"][0]["worktree"] = Value::Null;
        reg["tasks"][0]["task_runtime"]["completion_kind"] = json!("error_with_changes");
        assert!(select_next_ready_task(&reg, &parked_cfg(1)).is_none());
    }

    #[test]
    fn same_worktree_resume_can_be_disabled() {
        assert!(select_next_ready_task(&parked_registry(0), &parked_cfg(0)).is_none());
    }

    #[test]
    fn a_normally_assigned_task_is_still_skipped() {
        // Guard against loosening the original rule: a `todo` task holding a
        // worktree while its runtime is *not* failed is still mid-assignment
        // and must not be picked up.
        let registry = json!({
          "tasks": [
            {
              "id":"T-ASSIGNED","title":"assigned","state":"todo","priority":"1",
              "dependencies":[],"exclusive_resources":[],
              "worktree":{
                "worktree_path":"/repo/.macc/worktree/worker-01",
                "branch":"ai/codex/worker-01-2026"
              },
              "task_runtime":{"status":"running"}
            }
          ],
          "resource_locks": {}
        });
        assert!(select_next_ready_task(&registry, &parked_cfg(2)).is_none());
    }

    #[test]
    fn parked_task_without_a_branch_is_not_resumable() {
        // No branch means there are no commits to preserve; such a task must
        // not claim a resume slot.
        let registry = json!({
          "tasks": [
            {
              "id":"T-NOBRANCH","title":"no branch","state":"todo","priority":"1",
              "dependencies":[],"exclusive_resources":[],
              "worktree":{"worktree_path":"/repo/.macc/worktree/worker-01"},
              "task_runtime":{"status":"failed"}
            }
          ],
          "resource_locks": {}
        });
        assert!(select_next_ready_task(&registry, &parked_cfg(2)).is_none());
    }

    // ── Stall diagnosis ────────────────────────────────────────────────────
    //
    // When the coordinator aborts for lack of progress it used to report only
    // counts ("todo=3, active=0, blocked=0"), leaving the operator to guess.
    // These pin that each selector filter has a matching, specific explanation.

    fn reasons(registry: serde_json::Value, cfg: &TaskSelectorConfig) -> Vec<String> {
        let typed = TaskRegistry::from_value(&registry).expect("typed registry");
        diagnose_unschedulable_tasks(&typed, cfg)
            .into_iter()
            .map(|s| format!("{}|{}|{}", s.id, s.reason, s.branch.unwrap_or_default()))
            .collect()
    }

    #[test]
    fn diagnosis_names_a_task_stuck_holding_a_worktree() {
        // The exact shape that deadlocked a real run: parked with committed
        // work, retry budget spent, invisible in the counts.
        let out = reasons(parked_registry(3), &parked_cfg(1));
        assert_eq!(out.len(), 1, "got: {out:?}");
        assert!(out[0].starts_with("T-PARKED|worktree attached, not resumable"));
        assert!(
            out[0].contains("retry budget spent (3/1)"),
            "got: {}",
            out[0]
        );
        assert!(
            out[0].ends_with("|ai/codex/worker-01-2026"),
            "the branch must be reported so the unmerged work can be found: {}",
            out[0]
        );
    }

    #[test]
    fn diagnosis_names_unmet_dependencies() {
        let registry = json!({
          "tasks": [
            {"id":"A","state":"todo","priority":"1","dependencies":["DEP-1","DEP-2"],"exclusive_resources":[]},
            {"id":"DEP-1","state":"merged","priority":"1","dependencies":[],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        let out = reasons(registry, &parked_cfg(1));
        assert_eq!(out.len(), 1, "got: {out:?}");
        assert!(
            out[0].contains("waiting on dependencies: DEP-2"),
            "got: {}",
            out[0]
        );
        assert!(
            !out[0].contains("DEP-1"),
            "satisfied deps must not be listed"
        );
    }

    #[test]
    fn dependency_blocks_are_affected_tasks_not_additional_roots() {
        let registry=TaskRegistry::from_value(&json!({"tasks":[{"id":"ROOT","state":"blocked","task_runtime":{"last_error_code":"E103"}},{"id":"CHILD","state":"blocked","dependencies":["ROOT"],"task_runtime":{"last_error_code":"E905"}}]})).unwrap();
        let diagnosed = diagnose_unschedulable_tasks(&registry, &parked_cfg(1));
        assert_eq!(
            diagnosed
                .iter()
                .filter(|d| d.cause == DispatchWait::BlockedRoot)
                .count(),
            1
        );
        let child = diagnosed.iter().find(|d| d.id == "CHILD").unwrap();
        assert_eq!(child.cause, DispatchWait::BlockedDependency);
    }

    #[test]
    fn diagnosis_surfaces_blocked_root_and_transitive_dependency_path() {
        let registry = json!({
          "tasks": [
            {
              "id":"L4K-ROLLOUT-001","state":"blocked","dependencies":[],
              "task_runtime":{
                "status":"failed",
                "last_error_code":"E902",
                "last_error_message":"V-001 accessibility parity is unresolved"
              }
            },
            {"id":"L4K-ROLLOUT-ACCEPTANCE-001","state":"todo","dependencies":["L4K-ROLLOUT-001"]},
            {"id":"L4K-REACTFLOW-CLEANUP-001","state":"todo","dependencies":["L4K-ROLLOUT-ACCEPTANCE-001"]},
            {"id":"L4K-VERIFY-002","state":"todo","dependencies":["L4K-REACTFLOW-CLEANUP-001"]}
          ],
          "resource_locks": {}
        });
        let typed = TaskRegistry::from_value(&registry).expect("typed registry");
        let diagnosed = diagnose_unschedulable_tasks(&typed, &parked_cfg(1));

        let root = diagnosed
            .iter()
            .find(|task| task.cause == DispatchWait::BlockedRoot)
            .expect("blocked root");
        assert_eq!(root.id, "L4K-ROLLOUT-001");
        assert!(root.reason.contains("E902"));
        assert!(root.reason.contains("V-001"));

        let leaf = diagnosed
            .iter()
            .find(|task| task.id == "L4K-VERIFY-002")
            .expect("transitive dependent");
        assert_eq!(leaf.cause, DispatchWait::BlockedDependency);
        assert!(leaf.reason.contains(
            "L4K-VERIFY-002 -> L4K-REACTFLOW-CLEANUP-001 -> L4K-ROLLOUT-ACCEPTANCE-001 -> L4K-ROLLOUT-001"
        ));
        assert!(leaf.reason.contains("V-001"));
    }

    #[test]
    fn diagnosis_does_not_follow_satisfied_dependencies_to_old_blockers() {
        let registry = json!({
          "tasks": [
            {"id":"OLD-BLOCKER","state":"blocked","dependencies":[],"task_runtime":{"last_error_code":"E902"}},
            {"id":"ALREADY-MERGED","state":"merged","dependencies":["OLD-BLOCKER"]},
            {"id":"CURRENT","state":"todo","dependencies":["ALREADY-MERGED","MISSING"]}
          ],
          "resource_locks": {}
        });
        let typed = TaskRegistry::from_value(&registry).expect("typed registry");
        let diagnosed = diagnose_unschedulable_tasks(&typed, &parked_cfg(1));
        let current = diagnosed
            .iter()
            .find(|task| task.id == "CURRENT")
            .expect("current task diagnosis");

        assert_eq!(current.cause, DispatchWait::Other);
        assert_eq!(current.reason, "waiting on dependencies: MISSING");
    }

    #[test]
    fn diagnosis_names_held_exclusive_resources() {
        let registry = json!({
          "tasks": [
            {"id":"A","state":"todo","priority":"1","dependencies":[],"exclusive_resources":["shared-api"]}
          ],
          "resource_locks": { "shared-api": { "task_id": "OTHER" } }
        });
        let out = reasons(registry, &parked_cfg(1));
        assert!(
            out[0].contains("exclusive resources held: shared-api"),
            "got: {}",
            out[0]
        );
    }

    #[test]
    fn diagnosis_names_the_parallelism_cap() {
        let registry = json!({
          "tasks": [
            {"id":"RUNNING","state":"in_progress","priority":"1","tool":"codex","dependencies":[],"exclusive_resources":[]},
            {"id":"WAITING","state":"todo","priority":"1","dependencies":[],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        let cfg = TaskSelectorConfig {
            max_parallel: 1,
            ..parked_cfg(1)
        };
        let out = reasons(registry, &cfg);
        assert!(
            out[0].contains("parallelism cap reached"),
            "got: {}",
            out[0]
        );
    }

    #[test]
    fn diagnosis_names_a_missing_tool() {
        let registry = json!({
          "tasks": [
            {"id":"A","state":"todo","priority":"1","dependencies":[],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        let cfg = TaskSelectorConfig {
            enabled_tools: vec![],
            tool_priority: vec![],
            default_tool: String::new(),
            ..parked_cfg(1)
        };
        let out = reasons(registry, &cfg);
        assert!(out[0].contains("no eligible tool"), "got: {}", out[0]);
    }

    #[test]
    fn a_dispatchable_task_produces_no_diagnosis() {
        // The diagnosis must stay silent when nothing is actually wrong,
        // otherwise it becomes noise in every stall report.
        let registry = json!({
          "tasks": [
            {"id":"READY","state":"todo","priority":"1","dependencies":[],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        assert!(reasons(registry, &parked_cfg(1)).is_empty());
    }

    #[test]
    fn a_resumable_parked_task_is_not_reported_as_stuck() {
        // It still has budget, so it is dispatchable and must not be blamed.
        assert!(reasons(parked_registry(1), &parked_cfg(2)).is_empty());
    }

    #[test]
    fn a_clean_todo_task_carries_no_resume_worktree() {
        let registry = json!({
          "tasks": [
            {"id":"T-FRESH","title":"fresh","state":"todo","priority":"1","dependencies":[],"exclusive_resources":[]}
          ],
          "resource_locks": {}
        });
        let selected = select_next_ready_task(&registry, &parked_cfg(2)).expect("selected");
        assert_eq!(selected.id, "T-FRESH");
        assert!(selected.resume_worktree.is_none());
    }

    #[test]
    fn rejected_gate_does_not_satisfy_merge_dependency_and_blocks_transitively() {
        let value = json!({
          "tasks": [
            {
              "id":"ACCEPTANCE","state":"merged","gate":{"required_verdict":"accepted"},
              "task_runtime":{"gate_verdict":"rejected"}
            },
            {"id":"CLEANUP","state":"todo","priority":"1","dependencies":["ACCEPTANCE"]},
            {"id":"VERIFY","state":"todo","priority":"1","dependencies":["CLEANUP"]}
          ]
        });
        let mut registry = TaskRegistry::from_value(&value).expect("registry");

        let changed = reconcile_task_blocks(&mut registry, "2026-08-30T10:00:00Z");

        assert_eq!(changed, vec!["CLEANUP".to_string(), "VERIFY".to_string()]);
        assert_eq!(registry.find_task("CLEANUP").unwrap().state, "blocked");
        assert_eq!(
            registry
                .find_task("CLEANUP")
                .unwrap()
                .task_runtime
                .last_error_code
                .as_deref(),
            Some("E905")
        );
        assert!(registry
            .find_task("VERIFY")
            .unwrap()
            .task_runtime
            .last_error_message
            .as_deref()
            .unwrap()
            .contains("VERIFY -> CLEANUP"));
        assert!(select_next_ready_task_typed(&registry, &parked_cfg(1)).is_none());
    }

    #[test]
    fn accepting_gate_unblocks_propagated_dependants() {
        let value = json!({
          "tasks": [
            {
              "id":"ACCEPTANCE","state":"merged","gate":{"required_verdict":"accepted"},
              "task_runtime":{"gate_verdict":"rejected"}
            },
            {"id":"CLEANUP","state":"todo","priority":"1","dependencies":["ACCEPTANCE"]}
          ]
        });
        let mut registry = TaskRegistry::from_value(&value).expect("registry");
        reconcile_task_blocks(&mut registry, "2026-08-30T10:00:00Z");
        registry
            .find_task_mut("ACCEPTANCE")
            .unwrap()
            .task_runtime
            .gate_verdict = Some(crate::coordinator::model::GateVerdict::Accepted);

        reconcile_task_blocks(&mut registry, "2026-08-30T11:00:00Z");

        assert_eq!(registry.find_task("CLEANUP").unwrap().state, "todo");
        assert_eq!(
            select_next_ready_task_typed(&registry, &parked_cfg(1))
                .expect("cleanup ready")
                .id,
            "CLEANUP"
        );
    }

    #[test]
    fn propagated_blocks_follow_the_current_root_even_when_the_path_is_unchanged() {
        let mut registry = TaskRegistry::from_value(&json!({"tasks":[
            {"id":"ROOT","state":"blocked","task_runtime":{"last_error_code":"E902"}},
            {"id":"MID","state":"todo","dependencies":["ROOT"]},
            {"id":"LEAF","state":"todo","dependencies":["MID"]}
        ]}))
        .unwrap();
        reconcile_task_blocks(&mut registry, "before");
        let root = &mut registry.tasks[0].task_runtime;
        root.result_explanation = Some("stale worker error".into());
        root.set_last_error_details("E901", "worktree_ownership", "content conflict");
        assert_eq!(reconcile_task_blocks(&mut registry, "after").len(), 2);
        for id in ["MID", "LEAF"] {
            let rt = &registry.find_task(id).unwrap().task_runtime;
            let detail = rt.last_error.as_deref().unwrap();
            assert!(
                detail.contains("root ROOT")
                    && detail.contains("E901")
                    && detail.contains("content conflict"),
                "{detail}"
            );
            assert!(!detail.contains("E902") && !detail.contains("stale worker"));
            assert_eq!(rt.last_error_message, rt.last_error);
        }
        assert!(reconcile_task_blocks(&mut registry, "again").is_empty());
    }

    #[test]
    fn replacing_an_inherited_block_preserves_the_dependents_own_prerequisite() {
        let mut registry = TaskRegistry::from_value(&json!({"tasks":[
            {"id":"ROOT","state":"todo"},
            {"id":"MID","state":"blocked","dependencies":["ROOT"],
             "blocked_on_external":{"reason":"Report pending","clears_when":"Report available"},
             "task_runtime":{"last_error_code":"E905","result_explanation":"E902",
                "blocked_dependency_path":["MID","ROOT"],"unmet_preconditions":["E902"]}},
            {"id":"LEAF","state":"todo","dependencies":["MID"]}
        ]}))
        .unwrap();
        reconcile_task_blocks(&mut registry, "now");
        let mid = &registry.find_task("MID").unwrap().task_runtime;
        assert_eq!(mid.last_error_code.as_deref(), Some("E904"));
        assert!(!mid.extra.contains_key("blocked_dependency_path"));
        assert!(mid.result_explanation.is_none() && mid.unmet_preconditions.is_empty());
        let leaf = &registry.find_task("LEAF").unwrap().task_runtime;
        assert_eq!(leaf.last_error_code.as_deref(), Some("E905"));
        assert!(leaf.last_error.as_deref().unwrap().contains("E904"));
        assert!(reconcile_task_blocks(&mut registry, "again").is_empty());
    }

    #[test]
    fn declared_external_block_prevents_dispatch_until_resolved() {
        let value = json!({
          "tasks": [{
            "id":"FLEET-WINDOW","state":"todo","priority":"1",
            "blocked_on_external":{
              "reason":"fleet observation has not run",
              "clears_when":"seven-day window is complete",
              "tracking_id":"GAP-WP4-017"
            }
          }]
        });
        let mut registry = TaskRegistry::from_value(&value).expect("registry");
        reconcile_task_blocks(&mut registry, "2026-08-30T10:00:00Z");
        assert_eq!(registry.find_task("FLEET-WINDOW").unwrap().state, "blocked");
        assert_eq!(
            registry
                .find_task("FLEET-WINDOW")
                .unwrap()
                .task_runtime
                .last_error_code
                .as_deref(),
            Some("E904")
        );

        let task = registry.find_task_mut("FLEET-WINDOW").unwrap();
        task.task_runtime.external_block_resolution =
            Some(crate::coordinator::model::ExternalBlockResolution {
                block_digest: None,
                evidence: "window report 2026-09-06".to_string(),
                resolved_at: "2026-09-06T10:00:00Z".to_string(),
                block_reason: "fleet observation has not run".to_string(),
                tracking_id: Some("GAP-WP4-017".to_string()),
            });
        reconcile_task_blocks(&mut registry, "2026-09-06T10:00:00Z");
        assert_eq!(registry.find_task("FLEET-WINDOW").unwrap().state, "todo");
    }
}

#[cfg(test)]
mod precondition_reason_tests {
    use super::blocked_task_reason;
    use crate::coordinator::model::TaskRegistry;
    use serde_json::json;

    #[test]
    fn structured_preconditions_replace_a_truncated_log_header_for_any_code() {
        let registry = TaskRegistry::from_value(&json!({"tasks":[{
            "id":"WEB-BFF-002","state":"blocked",
            "task_runtime":{
                "last_error_code":"E901",
                "last_error_message":"# Performer log for task WEB-BFF-002",
                "unmet_preconditions":["allowed_paths must include apps/web/src/config.ts"]
            }
        }]}))
        .expect("registry");
        assert_eq!(
            blocked_task_reason(&registry.tasks[0]),
            "blocked (E901): unmet precondition: allowed_paths must include apps/web/src/config.ts"
        );
    }

    #[test]
    fn result_explanation_outranks_the_normalized_error_text() {
        let registry = TaskRegistry::from_value(&json!({"tasks":[{
            "id":"T","state":"blocked",
            "task_runtime":{
                "last_error_code":"E901",
                "last_error_message":"# Performer log for task T",
                "result_explanation":"schema migration 0042 is missing"
            }
        }]}))
        .expect("registry");
        assert_eq!(
            blocked_task_reason(&registry.tasks[0]),
            "blocked (E901): schema migration 0042 is missing"
        );
    }

    #[test]
    fn e903_root_reason_keeps_the_cannot_be_implemented_text_intact() {
        let registry = TaskRegistry::from_value(&json!({"tasks":[{
            "id":"SEC-API-003","state":"blocked",
            "task_runtime":{
                "last_error_code":"E903",
                "last_error_message":"Task SEC-API-003 cannot be implemented because the following precondition is not satisfied:\n  - SEC-CR-001 approval pending"
            }
        }]})).expect("registry");
        let reason = blocked_task_reason(&registry.tasks[0]);
        assert!(
            reason.starts_with("Task SEC-API-003 cannot be implemented"),
            "{reason}"
        );
        assert!(reason.ends_with("[E903]"), "{reason}");
        assert!(!reason.starts_with("blocked ("), "{reason}");
    }

    #[test]
    fn other_codes_keep_the_blocked_prefix() {
        let registry = TaskRegistry::from_value(&json!({"tasks":[{
            "id":"T","state":"blocked",
            "task_runtime":{"last_error_code":"E902","last_error_message":"budget spent"}
        }]}))
        .expect("registry");
        assert_eq!(
            blocked_task_reason(&registry.tasks[0]),
            "blocked (E902): budget spent"
        );
    }
}

#[cfg(test)]
mod human_gate_selection_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_human_gate_in_todo_is_never_selected_for_a_performer() {
        let registry = TaskRegistry::from_value(&json!({"tasks":[
            {"id":"SEC-ADR-003","state":"merged"},
            {"id":"SEC-APP-003","state":"todo","priority":"1","dependencies":["SEC-ADR-003"],
             "gate":{"kind":"human_approval","subject_task":"SEC-ADR-003",
                     "required_approvers":[{"role":"PRODUCT_OWNER"}]}}
        ]}))
        .unwrap();
        let config = TaskSelectorConfig {
            enabled_tools: vec!["codex".into()],
            default_tool: "codex".into(),
            max_parallel: 3,
            ..TaskSelectorConfig::default()
        };
        assert!(select_next_ready_task_typed(&registry, &config).is_none());
    }
}
