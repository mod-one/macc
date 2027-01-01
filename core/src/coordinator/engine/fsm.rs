use crate::config::{
    CanonicalConfig, CoordinatorConfig,
    CoordinatorConfigResolved as CanonicalCoordinatorConfigResolved,
};
use crate::coordinator::control_plane::CoordinatorLog;
use crate::coordinator::error_normalizer::{
    error_code_to_canonical_class, CanonicalClass, NormalizerRegistry, ToolError,
};
use crate::coordinator::model::{Task, TaskRegistry};
use crate::coordinator::rate_limit::RateLimitInfo;
use crate::coordinator::runtime::{
    merge_task_with_policy_native, process_branch_cleanup_queue, terminate_active_jobs,
    CoordinatorRunState,
};
use crate::coordinator::state_runtime::{
    cleanup_dead_runtime_tasks, clear_coordinator_pause_file, coordinator_pause_file_path,
    execute_startup_recovery_sweep, resume_paused_task_merge, set_task_paused_for_merge,
    write_coordinator_pause_file,
};
use crate::coordinator::EventKind;
use crate::coordinator::{
    CompletionAuthority, PerformerCompletionKind, RuntimeStatus, WorkflowState,
};
use crate::coordinator_storage::{
    coordinator_storage_bootstrap_sqlite_from_json, coordinator_storage_export_sqlite_to_json,
    CoordinatorStorageMode,
};
use crate::{MaccError, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::completion::{classify_completion_error, ErrorClassification};
use super::retry::resolve_retry_strategy;
use super::transitions::apply_state_transitions;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhaseTransition {
    pub mode: &'static str,
    pub next_state: WorkflowState,
    pub runtime_phase: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdvancePlan {
    RunPhase(PhaseTransition),
    Merge,
    MergeAfterReviewLimit,
    ReviewBudgetExhausted,
    Noop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewVerdict {
    Ok,
    ChangesRequested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkflowEvent {
    PhaseSucceeded(&'static str),
    PhaseFailed(&'static str),
    ReviewChangesRequested,
    MergeSucceeded,
    MergeFailed,
}

#[derive(Debug, Clone)]
pub struct AdvanceResult {
    pub progressed: bool,
    pub blocked_merge: Option<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoordinatorCounts {
    pub total: usize,
    pub todo: usize,
    pub active: usize,
    pub blocked: usize,
    pub merged: usize,
    /// Human approval gates waiting for a decision. Not work, not a stall:
    /// the run stays alive and idle until the quorum is met.
    pub waiting_approval: usize,
}

#[derive(Debug, Clone)]
pub struct DispatchClaimUpdate {
    pub task_id: String,
    pub tool: String,
    pub worktree_path: String,
    pub branch: String,
    pub base_branch: String,
    pub last_commit: String,
    pub session_id: String,
    pub active_session_id: Option<String>,
    pub pid: Option<i64>,
    pub phase: String,
    pub now: String,
    pub run_id: String,
    pub coordinator_epoch: i64,
}

/// Raw output captured from a performer process for error normalization.
/// Passed as part of [`JobCompletionInput`] when the caller has access to
/// the process's exit code and stdio streams.
#[derive(Debug, Clone, Default)]
pub struct NormalizerInput {
    /// Process exit code (non-zero indicates failure).
    pub exit_code: i32,
    /// Full stderr text from the performer process.
    pub stderr: String,
    /// Full stdout text from the performer process.
    pub stdout: String,
}

#[derive(Debug, Clone)]
pub struct JobCompletionInput {
    pub success: bool,
    pub attempt: usize,
    pub max_attempts: usize,
    pub timed_out: bool,
    pub phase_timeout_seconds: usize,
    pub elapsed_seconds: u64,
    pub status_text: String,
    pub completion_kind: Option<PerformerCompletionKind>,
    pub error_code: Option<String>,
    pub error_origin: Option<String>,
    pub error_message: Option<String>,
    pub result_explanation: Option<String>,
    /// Preconditions the tool reported as unsatisfied (`precondition_unmet`).
    pub unmet_preconditions: Vec<String>,
    pub auto_retry_error_codes: Vec<String>,
    pub auto_retry_max: usize,
    /// Base backoff delay in seconds for E601 rate-limit retries.
    /// Resolved from config; defaults to 30 when not set.
    pub backoff_base_seconds: u64,
    /// Maximum backoff delay in seconds for E601 rate-limit retries.
    /// Resolved from config; defaults to 300 when not set.
    pub backoff_max_seconds: u64,
    /// Raw performer output for per-adapter error normalization.
    /// `None` when the caller does not have access to the raw process output
    /// (e.g. in legacy paths or unit tests that pre-classify errors).
    pub normalizer_input: Option<NormalizerInput>,
}

#[derive(Debug, Clone)]
pub struct JobCompletionResult {
    pub should_retry: bool,
    pub status_label: &'static str,
    pub detail: String,
    pub completion_kind: Option<PerformerCompletionKind>,
    /// Canonical error classification produced by the per-adapter normalizer.
    /// `None` when the job succeeded or the normalizer was not invoked.
    pub tool_error: Option<ToolError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SalvageResult {
    Merged,
    ConflictProceedRetry,
    NoCommitsProceedRetry,
}

#[derive(Debug, Clone)]
pub enum AdvanceTaskAction {
    RunPhase {
        task_id: String,
        mode: &'static str,
        transition: PhaseTransition,
    },
    QueueMerge {
        task_id: String,
        branch: String,
        base: String,
        merge_context: MergeTaskContext,
    },
    /// Task is in a merge-ready state but has no branch recorded (e.g. the
    /// worktree was cleared by ghost cleanup before the job-exit was applied).
    /// Block it so the coordinator can make progress instead of spinning.
    BlockNoBranch {
        task_id: String,
    },
    BlockReviewBudget {
        task_id: String,
    },
}

/// Task metadata passed to the merge-fix hook so it can resolve conflicts
/// without needing to read the task registry from disk.
#[derive(Debug, Clone, Default)]
pub struct MergeTaskContext {
    pub review_skipped_at_limit: bool,
    pub retained_review: Option<crate::coordinator::model::RetainedReview>,
    pub tool: String,
    pub worktree_path: String,
    pub title: String,
    pub description: String,
    pub objective: String,
}

#[derive(Debug, Clone)]
pub struct DeadRuntimeCleanupEntry {
    pub task_id: String,
    pub old_state: String,
    pub phase: String,
    pub pid: i64,
    pub new_state: String,
}

#[derive(Debug, Clone)]
pub struct ControlPlaneLoopConfig {
    pub timeout: Option<Duration>,
    pub max_no_progress_cycles: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlPlaneDecision {
    Continue,
    Complete,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StallDiagnosis {
    pub lines: Vec<String>,
    pub disposition: StallDisposition,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StallDisposition {
    /// No registry diagnosis is available. Use the cycle counts.
    #[default]
    Unknown,
    WaitingForApproval,
    Blocked,
    Unexplained,
}

pub struct CoordinatorRunController {
    cfg: ControlPlaneLoopConfig,
    started: Instant,
    no_progress_cycles: usize,
    previous_counts: Option<CoordinatorCounts>,
}

#[async_trait]
pub trait ControlPlaneBackend {
    async fn on_cycle_start(&mut self, cycle: usize) -> Result<()>;
    /// Returns `Some((task_id, reason))` when a completed job's failure meets
    /// the coordinator integrity-pause condition (see
    /// `crate::coordinator::helpers::integrity_pause_reason`) and must halt
    /// the run for operator review rather than proceed to retry/dispatch.
    async fn monitor_active_jobs(&mut self) -> Result<Option<(String, String)>>;
    async fn monitor_merge_jobs(&mut self) -> Result<Option<(String, String)>>;
    async fn on_blocked_merge(&mut self, task_id: &str, reason: &str) -> Result<()>;
    /// Pause the run for operator review after an integrity condition is
    /// detected (see `monitor_active_jobs`). Mirrors `on_blocked_merge`'s
    /// wait-for-resume loop, but does not requeue the task on resume -- the
    /// task remains in its failed/needs-review state until the operator
    /// takes an explicit recovery action.
    async fn on_integrity_pause(&mut self, task_id: &str, reason: &str) -> Result<()>;
    async fn advance_tasks(&mut self) -> Result<AdvanceResult>;
    async fn dispatch_ready_tasks(&mut self) -> Result<usize>;
    async fn on_cycle_end(
        &mut self,
        cycle: usize,
        advance: &AdvanceResult,
        dispatched: usize,
    ) -> Result<CoordinatorCounts>;
    async fn sleep_between_cycles(&mut self) -> Result<()>;
    fn should_terminate_run(&self, _counts: &CoordinatorCounts) -> Option<String> {
        None
    }
    fn waiting_for_resources(&self) -> bool {
        false
    }
    fn last_dispatch_failure(&self) -> Option<String> {
        None
    }
    fn waiting_for_tools(&self) -> bool {
        false
    }
    /// Explain, one line per task, why nothing could be dispatched.
    ///
    /// Only called when a run is about to abort for lack of progress, so it may
    /// read the registry and git without slowing the normal path.
    fn diagnose_stall(&self) -> StallDiagnosis {
        StallDiagnosis::default()
    }
}

pub use super::advance_plan::plan_advance;

fn transition_workflow_state(
    from: WorkflowState,
    event: WorkflowEvent,
    next_state: Option<WorkflowState>,
) -> Result<WorkflowState> {
    let to = match (from, event) {
        // --- Success transitions ---
        (WorkflowState::InProgress, WorkflowEvent::PhaseSucceeded("test")) => {
            WorkflowState::Testing
        }
        (WorkflowState::InProgress, WorkflowEvent::PhaseSucceeded("review")) => {
            next_state.unwrap_or(WorkflowState::PrOpen)
        }
        (WorkflowState::Testing, WorkflowEvent::PhaseSucceeded("test")) => {
            next_state.unwrap_or(WorkflowState::Reviewing)
        }
        (WorkflowState::Testing, WorkflowEvent::PhaseSucceeded("review")) => {
            next_state.unwrap_or(WorkflowState::Reviewing)
        }
        (WorkflowState::Reviewing, WorkflowEvent::PhaseSucceeded("review")) => {
            next_state.unwrap_or(WorkflowState::PrOpen)
        }
        (WorkflowState::ChangesRequested, WorkflowEvent::PhaseSucceeded("fix")) => {
            next_state.unwrap_or(WorkflowState::PrOpen)
        }

        // --- Review verdict transitions ---
        (WorkflowState::InProgress, WorkflowEvent::ReviewChangesRequested) => {
            WorkflowState::ChangesRequested
        }
        (WorkflowState::Reviewing, WorkflowEvent::ReviewChangesRequested) => {
            WorkflowState::ChangesRequested
        }
        // The review ran while the task was still recorded in `testing` (the
        // review phase starts from `testing` and the state only moves to
        // `reviewing` with the verdict). A successful review is already
        // accepted from there; a changes-requested verdict must be too, or the
        // whole run aborts on a legitimate review outcome.
        (WorkflowState::Testing, WorkflowEvent::ReviewChangesRequested) => {
            WorkflowState::ChangesRequested
        }

        // --- Failure transitions ---
        (WorkflowState::InProgress, WorkflowEvent::PhaseFailed("dev" | "test")) => {
            WorkflowState::Blocked
        }
        (WorkflowState::InProgress, WorkflowEvent::PhaseFailed("review")) => WorkflowState::Blocked,
        (WorkflowState::Testing, WorkflowEvent::PhaseFailed("test")) => WorkflowState::InProgress,
        (WorkflowState::Reviewing, WorkflowEvent::PhaseFailed("review")) => WorkflowState::Blocked,
        (WorkflowState::Testing, WorkflowEvent::PhaseFailed("review")) => WorkflowState::Blocked,
        (WorkflowState::ChangesRequested, WorkflowEvent::PhaseFailed("fix")) => {
            WorkflowState::Blocked
        }

        // --- Merge transitions ---
        (WorkflowState::InProgress, WorkflowEvent::MergeSucceeded)
        | (WorkflowState::Testing, WorkflowEvent::MergeSucceeded)
        | (WorkflowState::Reviewing, WorkflowEvent::MergeSucceeded)
        | (WorkflowState::PrOpen, WorkflowEvent::MergeSucceeded)
        | (WorkflowState::ChangesRequested, WorkflowEvent::MergeSucceeded)
        | (WorkflowState::Queued, WorkflowEvent::MergeSucceeded) => WorkflowState::Merged,

        (WorkflowState::InProgress, WorkflowEvent::MergeFailed)
        | (WorkflowState::Testing, WorkflowEvent::MergeFailed)
        | (WorkflowState::Reviewing, WorkflowEvent::MergeFailed)
        | (WorkflowState::PrOpen, WorkflowEvent::MergeFailed)
        | (WorkflowState::ChangesRequested, WorkflowEvent::MergeFailed)
        | (WorkflowState::Queued, WorkflowEvent::MergeFailed) => WorkflowState::Blocked,
        _ => {
            return Err(MaccError::Coordinator {
                code: "invalid_transition",
                message: format!(
                    "Invalid coordinator FSM transition: from={} event={:?}",
                    from.as_str(),
                    event
                ),
            });
        }
    };

    if !crate::coordinator::is_valid_workflow_transition(from, to) {
        return Err(MaccError::Coordinator {
            code: "invalid_transition",
            message: format!(
                "Coordinator FSM produced invalid workflow transition {} -> {}",
                from.as_str(),
                to.as_str()
            ),
        });
    }

    Ok(to)
}

pub fn apply_dispatch_claim_in_registry(
    registry: &mut Value,
    update: &DispatchClaimUpdate,
) -> Result<()> {
    let mut typed = TaskRegistry::from_value(registry)?;
    let task = typed
        .find_task_mut(&update.task_id)
        .ok_or_else(|| MaccError::Coordinator {
            code: "task_not_found",
            message: format!("Task '{}' not found in registry", update.task_id),
        })?;
    apply_dispatch_claim_typed(task, update);
    *registry = typed.to_value()?;
    Ok(())
}

pub fn apply_dispatch_group_in_registry(
    registry: &mut Value,
    task_id: &str,
    group: Option<&crate::process_ownership::launched_group::LaunchedGroup>,
) -> Result<()> {
    let mut typed = TaskRegistry::from_value(registry)?;
    let task = typed
        .find_task_mut(task_id)
        .ok_or_else(|| MaccError::Coordinator {
            code: "task_not_found",
            message: format!("Task '{}' not found in registry", task_id),
        })?;
    apply_dispatch_pid_typed(task, group.map(|g| i64::from(g.leader)));
    task.task_runtime.heartbeat_source =
        group.map(|g| crate::coordinator::runtime::performer_source(task_id, g.generation));
    task.task_runtime.performer_group = group.cloned();
    *registry = typed.to_value()?;
    Ok(())
}

pub fn build_advance_actions(
    registry: &Value,
    active_merge_jobs: &HashSet<String>,
    now: &str,
    max_review_cycles: Option<usize>,
    phases: &crate::config::PhasesConfig,
    decisions_enabled: bool,
) -> Result<Vec<AdvanceTaskAction>> {
    let typed = TaskRegistry::from_value(registry)?;
    let mut actions = Vec::new();
    for task in &typed.tasks {
        // Skip tasks that are delayed (e.g. waiting for a throttled tool to
        // recover while preserving committed work on their worktree).
        if active_merge_jobs.contains(&task.id)
            || crate::coordinator::rate_limit::is_task_delayed(task, now)
        {
            continue;
        }
        let task_id = task.id.clone();
        match super::advance_plan::plan_task(task, max_review_cycles, phases, decisions_enabled) {
            AdvancePlan::RunPhase(transition) => {
                actions.push(AdvanceTaskAction::RunPhase {
                    task_id,
                    mode: transition.mode,
                    transition,
                });
            }
            plan @ (AdvancePlan::Merge | AdvancePlan::MergeAfterReviewLimit) => {
                let branch = task.branch().unwrap_or_default().to_string();
                if branch.is_empty() {
                    // Worktree/branch was cleared (e.g. by ghost cleanup) while
                    // the job-exit completion raced ahead and set the task to
                    // in_progress.  Block it so active > 0 does not spin the
                    // coordinator forever.
                    actions.push(AdvanceTaskAction::BlockNoBranch { task_id });
                    continue;
                }
                let base = task.base_branch("master");
                let merge_context = MergeTaskContext {
                    review_skipped_at_limit: plan == AdvancePlan::MergeAfterReviewLimit,
                    retained_review: task.task_runtime.retained_review.clone(),
                    tool: task.tool.clone().unwrap_or_default(),
                    worktree_path: task.worktree_path().unwrap_or_default().to_string(),
                    title: task.title.clone().unwrap_or_default(),
                    description: task
                        .extra
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    objective: task
                        .extra
                        .get("objective")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                };
                actions.push(AdvanceTaskAction::QueueMerge {
                    task_id,
                    branch,
                    base,
                    merge_context,
                });
            }
            AdvancePlan::ReviewBudgetExhausted => {
                actions.push(AdvanceTaskAction::BlockReviewBudget { task_id });
            }
            AdvancePlan::Noop => {}
        }
    }
    Ok(actions)
}

pub fn apply_phase_outcome_in_registry(
    registry: &mut Value,
    task_id: &str,
    mode: &'static str,
    transition: PhaseTransition,
    review_verdict: Option<ReviewVerdict>,
    phase_error: Option<&str>,
    now: &str,
) -> Result<()> {
    let mut typed = TaskRegistry::from_value(registry)?;
    let task = typed
        .find_task_mut(task_id)
        .ok_or_else(|| MaccError::Coordinator {
            code: "task_not_found",
            message: format!("Task '{}' not found in registry", task_id),
        })?;
    let before = task.clone();
    match apply_phase_outcome_typed(task, mode, transition, review_verdict, phase_error, now) {
        Ok(()) => {}
        // One task's outcome arriving in a state the FSM does not expect must
        // not abort the run for every other task: block that task (work and
        // worktree kept) with the explanation, and carry on.
        Err(MaccError::Coordinator {
            code: "invalid_transition",
            message,
        }) => {
            *task = before;
            block_unapplicable_phase_outcome(task, mode, &message, now);
        }
        Err(err) => return Err(err),
    }
    *registry = typed.to_value()?;
    Ok(())
}

/// Error code for a phase outcome the FSM could not apply.
pub const E910_PHASE_OUTCOME_UNAPPLICABLE: &str = "E910";

pub(crate) fn block_unapplicable_phase_outcome(
    task: &mut Task,
    mode: &str,
    message: &str,
    now: &str,
) {
    let from = task.state.clone();
    let detail = format!(
        "The {mode} phase result of {} could not be applied from state '{from}' ({message}). The task is blocked with its worktree and commits kept; inspect it, then run `macc coordinator unblock-task --task {} --evidence \"<evidence>\"` to resume.",
        task.id, task.id
    );
    task.set_workflow_state(WorkflowState::Blocked);
    let runtime = task.ensure_runtime();
    runtime.set_status(RuntimeStatus::Failed);
    runtime.current_phase = Some(mode.to_string());
    runtime.pid = None;
    runtime.set_last_error_details(
        E910_PHASE_OUTCOME_UNAPPLICABLE,
        "coordinator",
        detail.clone(),
    );
    runtime.last_error = Some(detail);
    task.touch_state_changed(now);
}

fn apply_phase_outcome_typed(
    task: &mut Task,
    mode: &'static str,
    transition: PhaseTransition,
    review_verdict: Option<ReviewVerdict>,
    phase_error: Option<&str>,
    now: &str,
) -> Result<()> {
    let task_id = task.id.clone();
    if let Some(reason) = phase_error {
        return apply_phase_failure_typed(task, mode, reason, now);
    }
    task.task_runtime.extra.remove("phase_tool_unavailable");
    if mode == "review" {
        let verdict = review_verdict.ok_or_else(|| {
            MaccError::Validation(format!(
                "Missing review verdict for task '{}' during review phase",
                task_id
            ))
        })?;
        let next = apply_review_phase_success_typed(task, verdict, now)?;
        if next == WorkflowState::PrOpen && task.pr_url.as_deref().unwrap_or_default().is_empty() {
            let branch = task.branch().unwrap_or("unknown");
            task.pr_url = Some(format!("local://{}", branch));
        }
        return Ok(());
    }
    apply_phase_success_typed(task, transition, now)?;
    if transition.next_state == WorkflowState::PrOpen
        && task.pr_url.as_deref().unwrap_or_default().is_empty()
    {
        let branch = task.branch().unwrap_or("unknown");
        task.pr_url = Some(format!("local://{}", branch));
    }
    Ok(())
}

pub fn apply_job_completion_in_registry(
    registry: &mut Value,
    task_id: &str,
    input: &JobCompletionInput,
    normalizer_registry: &NormalizerRegistry,
    now: &str,
) -> Result<JobCompletionResult> {
    let mut typed = TaskRegistry::from_value(registry)?;
    let task = typed
        .find_task_mut(task_id)
        .ok_or_else(|| MaccError::Coordinator {
            code: "task_not_found",
            message: format!("Task '{}' not found in registry", task_id),
        })?;
    let out = apply_job_completion_typed(task, input, normalizer_registry, now);
    crate::coordinator::task_selector::reconcile_task_blocks(&mut typed, now);
    *registry = typed.to_value()?;
    Ok(out)
}

pub fn apply_merge_result_in_registry(
    registry: &mut Value,
    task_id: &str,
    success: bool,
    reason: &str,
    now: &str,
) -> Result<()> {
    let mut typed = TaskRegistry::from_value(registry)?;
    let task = typed
        .find_task_mut(task_id)
        .ok_or_else(|| MaccError::Coordinator {
            code: "task_not_found",
            message: format!("Task '{}' not found in registry", task_id),
        })?;
    if success {
        apply_merge_success_typed(task, now)?
    } else {
        apply_merge_failure_typed(task, reason, now)?
    }
    crate::coordinator::task_selector::reconcile_task_blocks(&mut typed, now);
    *registry = typed.to_value()?;
    Ok(())
}

pub fn salvage_check_in_registry<FE>(
    registry: &mut Value,
    task_id: &str,
    repo_root: &Path,
    merge_ai_fix: bool,
    merge_hook_timeout: Option<u64>,
    now: &str,
    mut emit_event: FE,
) -> Result<SalvageResult>
where
    FE: FnMut(EventKind, &str, &str, &str, &str, &str),
{
    let mut typed = TaskRegistry::from_value(registry)?;
    let task = typed
        .find_task_mut(task_id)
        .ok_or_else(|| MaccError::Coordinator {
            code: "task_not_found",
            message: format!("Task '{}' not found in registry", task_id),
        })?;
    let out = salvage_check_typed(
        task,
        repo_root,
        merge_ai_fix,
        merge_hook_timeout,
        now,
        &mut emit_event,
    )?;
    *registry = typed.to_value()?;
    Ok(out)
}

pub fn ensure_runtime_object(task: &mut Value) {
    if !task
        .get("task_runtime")
        .map(Value::is_object)
        .unwrap_or(false)
    {
        task["task_runtime"] = json!({});
    }
}

fn parse_compat_task(task: &Value) -> Task {
    serde_json::from_value::<Task>(task.clone()).unwrap_or_default()
}

fn write_compat_task(task: &mut Value, typed: &Task) {
    if let Ok(serialized) = serde_json::to_value(typed) {
        *task = serialized;
    }
}

pub fn apply_dispatch_claim(task: &mut Value, update: &DispatchClaimUpdate) {
    let mut typed = parse_compat_task(task);
    apply_dispatch_claim_typed(&mut typed, update);
    write_compat_task(task, &typed);
}

pub fn apply_dispatch_pid(task: &mut Value, pid: Option<i64>) {
    let mut typed = parse_compat_task(task);
    apply_dispatch_pid_typed(&mut typed, pid);
    write_compat_task(task, &typed);
}

fn apply_dispatch_claim_typed(task: &mut Task, update: &DispatchClaimUpdate) {
    crate::session_store::checkpoints::recovery::handoff::transfer_claim(task, update);
    let tool_changed = task
        .task_tool()
        .or(task.task_runtime.last_session_tool.as_deref())
        .is_some_and(|previous| previous != update.tool);
    task.set_workflow_state(WorkflowState::Claimed);
    task.tool = Some(update.tool.clone());
    let worktree = task.ensure_worktree();
    worktree.worktree_path = Some(update.worktree_path.clone());
    worktree.branch = Some(update.branch.clone());
    worktree.base_branch = Some(update.base_branch.clone());
    worktree.last_commit = Some(update.last_commit.clone());
    worktree.session_id = Some(update.session_id.clone());
    let runtime = task.ensure_runtime();
    runtime
        .extra
        .remove(crate::coordinator::repair_handoff::RESUME_KEY);
    runtime
        .extra
        .remove(crate::coordinator::scoped_prd::INCIDENT_KEY);
    runtime.extra.remove("dispatch_preparation_failure");
    runtime.extra.remove("retained_dispatch_recovery");
    runtime
        .extra
        .remove(crate::coordinator::scoped_prd::RECOVERY_KEY);
    runtime.set_status(RuntimeStatus::Dispatched);
    runtime.current_phase = Some(update.phase.clone());
    runtime.start_attempt(&update.now);
    runtime.phase_started_at = Some(update.now.clone());
    runtime.last_heartbeat = None;
    runtime.heartbeat_source = None;
    runtime.run_id = Some(update.run_id.clone());
    runtime.coordinator_epoch = Some(update.coordinator_epoch);
    runtime.claim_id = Some(update.session_id.clone());
    if tool_changed {
        // Work is portable across tools; their conversation IDs are not.
        runtime.active_session_id = update.active_session_id.clone();
    } else if let Some(active_session_id) = update.active_session_id.as_ref() {
        runtime.active_session_id = Some(active_session_id.clone());
    }
    let log_prefix = format!(".macc/log/performer/{}/{}", update.task_id, update.run_id);
    runtime.events_log = Some(format!("{}.events.jsonl", log_prefix));
    runtime.stdout_log = Some(format!("{}.stdout.log", log_prefix));
    runtime.stderr_log = Some(format!("{}.stderr.log", log_prefix));
    runtime.performer_group = None;
    runtime.pid = update.pid;
    task.touch_state_changed(&update.now);
}

fn apply_dispatch_pid_typed(task: &mut Task, pid: Option<i64>) {
    let runtime = task.ensure_runtime();
    runtime.pid = pid;
    runtime.set_status(RuntimeStatus::Running);
}

pub fn apply_phase_success(task: &mut Value, transition: PhaseTransition, now: &str) -> Result<()> {
    let mut typed = parse_compat_task(task);
    apply_phase_success_typed(&mut typed, transition, now)?;
    write_compat_task(task, &typed);
    Ok(())
}

pub fn apply_review_phase_success(
    task: &mut Value,
    verdict: ReviewVerdict,
    now: &str,
) -> Result<WorkflowState> {
    let mut typed = parse_compat_task(task);
    let to = apply_review_phase_success_typed(&mut typed, verdict, now)?;
    write_compat_task(task, &typed);
    Ok(to)
}

pub fn apply_phase_failure(
    task: &mut Value,
    phase_mode: &'static str,
    reason: &str,
    now: &str,
) -> Result<()> {
    let mut typed = parse_compat_task(task);
    apply_phase_failure_typed(&mut typed, phase_mode, reason, now)?;
    write_compat_task(task, &typed);
    Ok(())
}

pub fn apply_merge_success(task: &mut Value, now: &str) -> Result<()> {
    let mut typed = parse_compat_task(task);
    apply_merge_success_typed(&mut typed, now)?;
    write_compat_task(task, &typed);
    Ok(())
}

pub fn apply_merge_failure(task: &mut Value, reason: &str, now: &str) -> Result<()> {
    let mut typed = parse_compat_task(task);
    apply_merge_failure_typed(&mut typed, reason, now)?;
    write_compat_task(task, &typed);
    Ok(())
}

pub fn apply_job_completion(
    task: &mut Value,
    input: &JobCompletionInput,
    normalizer_registry: &NormalizerRegistry,
    now: &str,
) -> JobCompletionResult {
    let mut typed = parse_compat_task(task);
    let result = apply_job_completion_typed(&mut typed, input, normalizer_registry, now);
    write_compat_task(task, &typed);
    result
}

fn task_workflow_state_typed(task: &Task) -> Result<WorkflowState> {
    task.workflow_state().ok_or_else(|| {
        MaccError::Validation(format!(
            "Invalid coordinator workflow state '{}'",
            task.state
        ))
    })
}

pub(crate) fn apply_phase_success_typed(
    task: &mut Task,
    transition: PhaseTransition,
    now: &str,
) -> Result<()> {
    let from = task_workflow_state_typed(task)?;
    let to = transition_workflow_state(
        from,
        WorkflowEvent::PhaseSucceeded(transition.mode),
        Some(transition.next_state),
    )?;
    if to != transition.next_state {
        return Err(MaccError::Validation(format!(
            "Coordinator FSM mismatch for mode='{}': expected next={} got {}",
            transition.mode,
            transition.next_state.as_str(),
            to.as_str()
        )));
    }
    task.set_workflow_state(to);
    let runtime = task.ensure_runtime();
    runtime
        .extra
        .remove(crate::coordinator::repair_handoff::CANDIDATE_KEY);
    super::phase_failure::clear(runtime);
    runtime.set_status(RuntimeStatus::PhaseDone);
    runtime.current_phase = Some(transition.runtime_phase.to_string());
    if transition.mode == "test" {
        runtime
            .extra
            .remove(crate::coordinator::model::TaskRuntime::TEST_REQUEST);
    }
    if transition.mode == "fix" {
        runtime.extra.remove("review_objections");
        if runtime
            .extra
            .remove("compliance_correction_pending")
            .is_some()
        {
            runtime
                .extra
                .insert("compliance_review_required".into(), serde_json::json!(true));
        }
        runtime.record_review_correction();
        if runtime
            .extra
            .remove("suspended_fix_review_required")
            .is_some()
        {
            runtime.extra.insert(
                "review_refresh_required".into(),
                serde_json::json!("Resumed correction requires a fresh independent review"),
            );
        }
    }
    runtime.pid = None;
    runtime.delayed_until = None;
    task.touch_state_changed(now);
    Ok(())
}

pub(crate) fn apply_review_phase_success_typed(
    task: &mut Task,
    verdict: ReviewVerdict,
    now: &str,
) -> Result<WorkflowState> {
    let from = task_workflow_state_typed(task)?;
    let to = match verdict {
        ReviewVerdict::Ok => transition_workflow_state(
            from,
            WorkflowEvent::PhaseSucceeded("review"),
            Some(WorkflowState::PrOpen),
        )?,
        ReviewVerdict::ChangesRequested => transition_workflow_state(
            from,
            WorkflowEvent::ReviewChangesRequested,
            Some(WorkflowState::ChangesRequested),
        )?,
    };
    task.set_workflow_state(to);
    let runtime = task.ensure_runtime();
    super::phase_failure::clear(runtime);
    runtime
        .extra
        .remove(crate::coordinator::repair_handoff::CANDIDATE_KEY);
    runtime.set_status(RuntimeStatus::PhaseDone);
    runtime.current_phase = Some("review".to_string());
    runtime.pid = None;
    runtime.delayed_until = None;
    let refresh = runtime.extra.remove("review_refresh_required").is_some();
    runtime.extra.remove("review_objections");
    let compliance = runtime.extra.remove("compliance_review_required").is_some();
    runtime.record_review_verdict(verdict == ReviewVerdict::Ok);
    if verdict == ReviewVerdict::ChangesRequested
        && (refresh
            || compliance
            || runtime
                .extra
                .get("decision_has_bindings")
                .and_then(Value::as_bool)
                == Some(true))
    {
        runtime.extra.insert(
            "compliance_correction_pending".into(),
            serde_json::json!(true),
        );
    }
    task.touch_state_changed(now);
    Ok(to)
}

pub(crate) fn apply_phase_failure_typed(
    task: &mut Task,
    phase_mode: &'static str,
    reason: &str,
    now: &str,
) -> Result<()> {
    let from = task_workflow_state_typed(task)?;
    let active_phase = matches!(
        (from, phase_mode),
        (WorkflowState::InProgress, "dev" | "test" | "review")
            | (WorkflowState::Testing, "test" | "review")
            | (WorkflowState::Reviewing, "review")
            | (WorkflowState::ChangesRequested, "fix")
    );
    // A genuine unmet prerequisite never becomes a test retry or an E910
    // solely because tests start from in_progress and finish in testing.
    // Other unexpected phase/state pairs still use the strict FSM refusal.
    let to = if active_phase && super::phase_failure::is_precondition(reason) {
        WorkflowState::Blocked
    } else {
        transition_workflow_state(from, WorkflowEvent::PhaseFailed(phase_mode), None)?
    };
    task.set_workflow_state(to);
    let runtime = task.ensure_runtime();
    super::phase_failure::record(runtime, phase_mode, reason);
    runtime.pid = None;
    crate::coordinator::precondition_scope::annotate_phase(task);
    task.touch_state_changed(now);
    Ok(())
}

pub(crate) fn apply_merge_success_typed(task: &mut Task, now: &str) -> Result<()> {
    let from = task_workflow_state_typed(task)?;
    let to = transition_workflow_state(
        from,
        WorkflowEvent::MergeSucceeded,
        Some(WorkflowState::Merged),
    )?;
    task.set_workflow_state(to);
    let runtime = task.ensure_runtime();
    runtime.set_status(RuntimeStatus::Idle);
    runtime.pid = None;
    task.touch_state_changed(now);
    Ok(())
}

pub(crate) fn apply_merge_failure_typed(task: &mut Task, reason: &str, now: &str) -> Result<()> {
    let from = task_workflow_state_typed(task)?;
    let to = transition_workflow_state(
        from,
        WorkflowEvent::MergeFailed,
        Some(WorkflowState::Blocked),
    )?;
    task.set_workflow_state(to);
    let runtime = task.ensure_runtime();
    runtime.set_status(RuntimeStatus::Paused);
    runtime.current_phase = Some("merge".to_string());
    runtime.last_error = Some(reason.to_string());
    runtime.pid = None;
    task.touch_state_changed(now);
    Ok(())
}

/// Store a classified [`ToolError`] (and, when applicable, [`RateLimitInfo`])
/// into `task_runtime.extra` for diagnostics and downstream consumers.
pub(super) fn store_classified_error_in_extra(
    runtime: &mut crate::coordinator::model::TaskRuntime,
    tool_error: &Option<ToolError>,
    now_ts: u64,
) {
    let Some(te) = tool_error else { return };
    if let Ok(v) = serde_json::to_value(te) {
        runtime.extra.insert("tool_error".to_string(), v);
    }
    if matches!(
        te.canonical_class,
        CanonicalClass::RateLimit | CanonicalClass::QuotaExhausted
    ) {
        let rli = RateLimitInfo {
            tool_id: te.provider.clone(),
            error_code: te.error_code.clone(),
            retry_after_seconds: te.retry_after_seconds,
            detected_at: now_ts,
            source_header: None,
        };
        if let Ok(v) = serde_json::to_value(&rli) {
            runtime.extra.insert("rate_limit_info".to_string(), v);
        }
    }
}

pub(super) fn capture_last_assignment_before_clear(task: &mut Task) {
    let (last_worktree_path, last_branch) = match task.worktree.as_ref() {
        Some(worktree) => (
            worktree
                .worktree_path
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            worktree
                .branch
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
        ),
        None => (None, None),
    };
    let runtime = task.ensure_runtime();
    if let Some(path) = last_worktree_path {
        runtime.last_worktree_path = Some(path);
    }
    if let Some(branch) = last_branch {
        runtime.last_branch = Some(branch);
    }
}

pub(super) fn preserve_active_session_chain(task: &mut Task) {
    let tool = task.tool.clone();
    let active_session = task
        .task_runtime
        .active_session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            task.session_id()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        });
    if let Some(session_id) = active_session {
        let runtime = task.ensure_runtime();
        runtime.last_session_id = Some(session_id);
        runtime.last_session_tool = tool;
    }
}

fn git_path_for(worktree_path: &Path, relative_path: &str) -> Option<PathBuf> {
    let output = crate::git::run_git_output_mapped(
        worktree_path,
        &["rev-parse", "--git-path", relative_path],
        "resolve git path",
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let resolved = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if resolved.is_empty() {
        return None;
    }
    let git_path = PathBuf::from(resolved);
    Some(if git_path.is_absolute() {
        git_path
    } else {
        worktree_path.join(git_path)
    })
}

pub fn is_worktree_healthy(worktree_path: &Path) -> bool {
    if !worktree_path.exists() || !worktree_path.is_dir() {
        return false;
    }

    let inside_worktree = crate::git::run_git_output_mapped(
        worktree_path,
        &["rev-parse", "--is-inside-work-tree"],
        "check git worktree",
    )
    .ok()
    .map(|output| {
        output.status.success()
            && String::from_utf8_lossy(&output.stdout)
                .trim()
                .eq_ignore_ascii_case("true")
    })
    .unwrap_or(false);
    if !inside_worktree {
        return false;
    }

    // Any lock file indicates concurrent git mutation; avoid reusing this slot.
    let has_lock = ["index.lock", "HEAD.lock", "packed-refs.lock"]
        .iter()
        .any(|path| git_path_for(worktree_path, path).is_some_and(|p| p.exists()));
    if has_lock {
        return false;
    }

    // Active merge/rebase state is unsafe for a retry-on-same-worktree run.
    let has_rebase_or_merge = ["MERGE_HEAD", "rebase-apply", "rebase-merge"]
        .iter()
        .any(|path| git_path_for(worktree_path, path).is_some_and(|p| p.exists()));
    if has_rebase_or_merge {
        return false;
    }

    true
}

fn salvage_check_typed<FE>(
    task: &mut Task,
    repo_root: &Path,
    merge_ai_fix: bool,
    merge_hook_timeout: Option<u64>,
    now: &str,
    emit_event: &mut FE,
) -> Result<SalvageResult>
where
    FE: FnMut(EventKind, &str, &str, &str, &str, &str),
{
    let runtime = &task.task_runtime;
    let worktree_path = task
        .worktree_path()
        .or(runtime.last_worktree_path.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let branch = task
        .branch()
        .or(runtime.last_branch.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let Some(worktree_path) = worktree_path else {
        return Ok(SalvageResult::NoCommitsProceedRetry);
    };
    let Some(branch) = branch else {
        return Ok(SalvageResult::NoCommitsProceedRetry);
    };
    let base_branch = task.base_branch("master").to_string();
    // A failed attempt is not authority to publish a branch. Retry validation on
    // the retained checkout unless this exact task tip is already delivered.
    if !crate::coordinator::delivery_evidence::retained_tip_delivered(
        repo_root,
        task,
        &branch,
        &base_branch,
    )? {
        task.ensure_runtime().retained_review = Some(Default::default());
        return Ok(SalvageResult::NoCommitsProceedRetry);
    }
    let Some(delivered_commit) = task.task_runtime.extra["completion_commit_sha"].as_str() else {
        return Ok(SalvageResult::NoCommitsProceedRetry);
    };

    let description = task
        .extra
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let objective = task
        .extra
        .get("objective")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let merge_context = MergeTaskContext {
        review_skipped_at_limit: false,
        retained_review: Some(crate::coordinator::model::RetainedReview {
            approved_commit: Some(delivered_commit.into()),
        }),
        tool: task.tool.clone().unwrap_or_default(),
        worktree_path,
        title: task.title.clone().unwrap_or_default(),
        description,
        objective,
    };
    match merge_task_with_policy_native(
        repo_root,
        task.id.as_str(),
        &branch,
        &base_branch,
        merge_ai_fix,
        merge_hook_timeout,
        &merge_context,
        emit_event,
    ) {
        Ok(Ok(())) => {
            task.set_workflow_state(WorkflowState::Merged);
            let runtime = task.ensure_runtime();
            runtime.set_status(RuntimeStatus::Idle);
            runtime.current_phase = None;
            runtime.pid = None;
            task.touch_state_changed(now);
            Ok(SalvageResult::Merged)
        }
        Ok(Err(_)) | Err(_) => Ok(SalvageResult::ConflictProceedRetry),
    }
}

#[derive(Debug, Clone)]
pub(super) struct CompletionErrorDetails {
    pub(super) code: String,
    pub(super) origin: String,
    pub(super) message: String,
}

impl CompletionErrorDetails {
    pub(super) fn from_classification(classification: &ErrorClassification) -> Self {
        Self {
            code: classification.error_code.clone(),
            origin: classification.error_origin.clone(),
            message: classification.error_message.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct CoordinatorConfigResolved {
    pub(super) auto_retry_error_codes: Vec<String>,
    pub(super) auto_retry_max: usize,
    pub(super) backoff_base_seconds: u64,
    pub(super) backoff_max_seconds: u64,
}

impl CoordinatorConfigResolved {
    fn from_input(input: &JobCompletionInput) -> Self {
        Self {
            auto_retry_error_codes: input.auto_retry_error_codes.clone(),
            auto_retry_max: input.auto_retry_max,
            backoff_base_seconds: input.backoff_base_seconds,
            backoff_max_seconds: input.backoff_max_seconds,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) enum RetryOutcome {
    ToolReportedError {
        completion_kind: PerformerCompletionKind,
        tool_error: Option<ToolError>,
    },
    AttemptRetry {
        error: CompletionErrorDetails,
        tool_error: Option<ToolError>,
        now_ts: u64,
    },
    RateLimitBackoff {
        backoff: u64,
        delayed_until: String,
        error: CompletionErrorDetails,
        tool_error: Option<ToolError>,
        now_ts: u64,
    },
    QuotaExhaustedRequeue {
        cooldown: u64,
        error: CompletionErrorDetails,
        tool_error: Option<ToolError>,
        now_ts: u64,
    },
    AutoRetry {
        error: CompletionErrorDetails,
        tool_error: Option<ToolError>,
        now_ts: u64,
    },
}

#[derive(Debug, Clone)]
pub(super) enum BlockOutcome {
    InvalidInput,
    TerminalFailure {
        error: CompletionErrorDetails,
        tool_error: Box<Option<ToolError>>,
        now_ts: u64,
    },
    /// A tool-reported task error has used up its re-dispatch budget.
    ///
    /// It must not go back to `todo`: failures without changes would otherwise
    /// be re-dispatched forever, while a task retaining committed work would sit
    /// unschedulable once its same-worktree budget was spent. Blocking makes the
    /// exhausted task and its explanation visible to the operator.
    RetryBudgetExhausted {
        completion_kind: PerformerCompletionKind,
        tool_error: Box<Option<ToolError>>,
        retries: usize,
    },
    /// A semantically terminal performer report. Unlike retry exhaustion this
    /// does not imply malfunction and consumes no additional dispatch.
    ToolReportedTerminal {
        preflight: bool,
        completion_kind: PerformerCompletionKind,
        error_code: &'static str,
        attempts: usize,
    },
}

#[allow(dead_code)]
fn apply_job_completion_typed(
    task: &mut Task,
    input: &JobCompletionInput,
    normalizer_registry: &NormalizerRegistry,
    now: &str,
) -> JobCompletionResult {
    let worktree_path = task.worktree_path().map(str::to_string);
    let has_commits_ahead_of_base = worktree_path
        .as_deref()
        .map(|worktree_path| {
            let base_branch = task.base_branch("master");
            crate::git::has_commits_ahead(Path::new(worktree_path), &base_branch)
        })
        .unwrap_or(false);
    let is_healthy_worktree = worktree_path
        .as_deref()
        .map(|path| is_worktree_healthy(Path::new(path)))
        .unwrap_or(false);
    let normalizer = task
        .tool
        .as_deref()
        .and_then(|tool_id| normalizer_registry.get(tool_id));
    let classification =
        classify_completion_error(input, normalizer.as_deref(), has_commits_ahead_of_base);
    debug_assert!(
        classification.tool_error.is_some()
            || classification.canonical_class
                == error_code_to_canonical_class(&classification.error_code)
    );
    debug_assert!(
        classification.completion_authority != CompletionAuthority::IpcSignal
            || input.completion_kind.is_some()
    );
    let config = CoordinatorConfigResolved::from_input(input);
    let strategy = resolve_retry_strategy(
        task,
        input,
        &classification,
        &config,
        is_healthy_worktree,
        now,
    );
    task.task_runtime.result_explanation = input
        .result_explanation
        .clone()
        .filter(|v| crate::coordinator::result_protocol::valid_explanation(v));
    task.task_runtime.unmet_preconditions = input.unmet_preconditions.clone();
    apply_state_transitions(task, &strategy, now)
}

pub fn set_task_gate_verdict_in_registry(
    registry: &mut Value,
    task_id: &str,
    verdict: crate::coordinator::model::GateVerdict,
) -> Result<()> {
    let mut typed = TaskRegistry::from_value(registry)?;
    let task = typed
        .find_task_mut(task_id)
        .ok_or_else(|| MaccError::Coordinator {
            code: "task_not_found",
            message: format!("Task '{task_id}' not found in registry"),
        })?;
    if task.is_human_approval_gate() {
        // A tool can never decide a human approval. Ignore, do not fail the
        // cycle: the attempt is recorded by the caller's event log.
        return Ok(());
    }
    task.task_runtime.gate_verdict = Some(verdict);
    *registry = typed.to_value()?;
    Ok(())
}

pub(super) fn should_auto_retry_error_code(
    code: &str,
    list: &[String],
    max_retries: usize,
    current_retries: usize,
) -> bool {
    if code.is_empty() || max_retries == 0 {
        return false;
    }
    if current_retries >= max_retries {
        return false;
    }
    list.iter().any(|entry| entry.trim() == code)
}

/// Reclaim tasks whose performer process is gone.
///
/// `is_pid_running` and `has_terminal_result` are injected so this stays a pure
/// decision function.
///
/// `has_terminal_result(task_id, claim_id)` answers "has this claim already
/// reported a result?" from the durable event log. It is the difference between
/// a performer that **crashed** and one that **finished and exited** -- both
/// look identical to a PID check, and both stop sending heartbeats. Without it,
/// a control-plane loop that falls behind its own grace window (which happens
/// whenever several performers saturate the machine) reclaims tasks that
/// succeeded, discarding the worktree that holds their committed work. The
/// performer's result is persisted on receipt, so it is already on record well
/// before the loop gets round to consuming it.
///
/// The retention check reports the reason to preserve the worktree, including
/// commits the base branch does not have. Requeuing clears the worktree, and
/// that attachment is the only record of which branch holds those commits --
/// once it is gone the work is reachable only by digging through reflogs. Such a
/// task is blocked instead, keeping the pointer intact for an operator. It
/// preserves the assignment if Git cannot verify it.
pub fn cleanup_dead_runtime_tasks_in_registry_with<F, G, H>(
    registry: &mut Value,
    now: &str,
    heartbeat_grace_seconds: i64,
    mut is_pid_running: F,
    has_terminal_result: G,
    holds_unmerged_work: H,
) -> Result<Vec<DeadRuntimeCleanupEntry>>
where
    F: FnMut(i64) -> bool,
    G: FnMut(&str, &str) -> bool,
    H: FnMut(&Task) -> Option<&'static str>,
{
    cleanup_dead_workers(
        registry,
        now,
        heartbeat_grace_seconds,
        |_, pid| is_pid_running(pid),
        has_terminal_result,
        holds_unmerged_work,
    )
}

pub(crate) fn cleanup_dead_workers<F, G, H>(
    registry: &mut Value,
    now: &str,
    heartbeat_grace_seconds: i64,
    mut occupied: F,
    mut has_terminal_result: G,
    mut holds_unmerged_work: H,
) -> Result<Vec<DeadRuntimeCleanupEntry>>
where
    F: FnMut(&Task, i64) -> bool,
    G: FnMut(&str, &str) -> bool,
    H: FnMut(&Task) -> Option<&'static str>,
{
    let now_ts = chrono::DateTime::parse_from_rfc3339(now)
        .ok()
        .map(|dt| dt.timestamp())
        .unwrap_or_default();
    let mut cleaned = Vec::new();
    let mut typed = TaskRegistry::from_value(registry)?;
    for task in typed.tasks.iter_mut() {
        let Some(pid) = task.runtime_pid() else {
            continue;
        };
        let runtime_status = task.runtime_status();
        if runtime_status != RuntimeStatus::Running
            || task.manual_review_held()
            || occupied(task, pid)
        {
            continue;
        }
        // The process is gone -- but did it die, or did it finish? If a result
        // for this exact claim is already recorded, the performer completed and
        // exited normally; the completion is simply still queued for the loop to
        // apply. Reclaiming here would clear the task's worktree and strand the
        // commits it just made.
        if let Some(claim_id) = task.task_runtime.claim_id.as_deref() {
            if has_terminal_result(&task.id, claim_id) {
                continue;
            }
        }
        if heartbeat_grace_seconds > 0 {
            let within_grace = task
                .task_runtime
                .last_heartbeat
                .as_deref()
                .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
                .map(|dt| now_ts.saturating_sub(dt.timestamp()) <= heartbeat_grace_seconds)
                .unwrap_or(false);
            if within_grace {
                continue;
            }
        }

        let task_id = task.id.clone();
        let phase = task.current_phase().to_string();
        let old_state = task.state.clone();
        let branch = task.branch().unwrap_or_default().to_string();
        // Checked before the runtime is borrowed mutably below.
        let retained = if branch.is_empty() && !task.has_worktree_attached() {
            None
        } else {
            holds_unmerged_work(task)
        };

        let runtime = task.ensure_runtime();
        runtime.pid = None;
        runtime.set_status(RuntimeStatus::Stale);
        runtime.last_error_code =
            Some(crate::coordinator::error_normalizer::E414_PERFORMER_PROCESS_DEAD.to_string());

        let requeue =
            old_state == WorkflowState::Claimed.as_str() && phase == "dev" && retained.is_none();
        let new_state = if requeue {
            runtime.last_error = Some(format!("runtime pid {} is not running; auto-reset", pid));
            task.set_workflow_state(WorkflowState::Todo);
            task.assignee = None;
            // Nothing committed on the branch, so the attachment records nothing
            // worth keeping -- release it so the task can be dispatched fresh.
            task.worktree = None;
            WorkflowState::Todo.as_str().to_string()
        } else {
            // Keep the worktree attached. It names the branch holding the
            // commits, and it is what lets later recovery steps (abandonment
            // tagging, `macc coordinator status`) attribute that work to this
            // task rather than reporting it as unknown.
            let detail = if let Some(reason) = retained {
                format!(
                    "runtime pid {} is not running; {reason} (branch {}) -- worktree retained for recovery",
                    pid, branch
                )
            } else {
                format!(
                    "runtime pid {pid} is not running; retained phase {phase} requires recovery"
                )
            };
            runtime.last_error_message = Some(detail.clone());
            runtime.last_error = Some(detail);
            task.set_workflow_state(WorkflowState::Blocked);
            WorkflowState::Blocked.as_str().to_string()
        };
        task.touch_state_changed(now);

        cleaned.push(DeadRuntimeCleanupEntry {
            task_id,
            old_state,
            phase,
            pid,
            new_state,
        });
    }
    *registry = typed.to_value()?;
    Ok(cleaned)
}

impl CoordinatorRunController {
    pub fn new(cfg: ControlPlaneLoopConfig) -> Self {
        Self {
            cfg,
            started: Instant::now(),
            no_progress_cycles: 0,
            previous_counts: None,
        }
    }

    pub fn on_cycle_counts(
        &mut self,
        counts: CoordinatorCounts,
        last_dispatch_failure: Option<&str>,
    ) -> Result<ControlPlaneDecision> {
        self.on_cycle_counts_with(counts, last_dispatch_failure, StallDiagnosis::default)
    }

    /// As [`Self::on_cycle_counts`], but able to explain a stall.
    ///
    /// `diagnose` is only invoked when the run is actually about to abort for
    /// lack of progress, so the (registry-reading) diagnosis costs nothing on
    /// the normal path. Reporting bare counts leaves the operator to guess why
    /// nothing moved; naming the stuck tasks and their causes is the difference
    /// between an actionable failure and a mystery.
    pub fn on_cycle_counts_with<F>(
        &mut self,
        counts: CoordinatorCounts,
        last_dispatch_failure: Option<&str>,
        diagnose: F,
    ) -> Result<ControlPlaneDecision>
    where
        F: FnOnce() -> StallDiagnosis,
    {
        // With no queued work an open gate can wait indefinitely without a worker.
        // With queued work, diagnose its dependencies before suppressing the watchdog.
        if counts.waiting_approval > 0 && counts.active == 0 && counts.todo == 0 {
            self.no_progress_cycles = 0;
            self.previous_counts = Some(counts);
            return Ok(ControlPlaneDecision::Continue);
        }

        if counts.todo == 0 && counts.active == 0 {
            if counts.blocked > 0 {
                let stalled = diagnose();
                let details = stalled
                    .lines
                    .iter()
                    .map(|line| format!("  - {line}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err(MaccError::Validation(format!(
                    "Coordinator cannot continue: the run finished with blocked tasks ({}).{}{}\nInspect the blocked task, fix its recorded cause, then retry the coordinator.",
                    counts.blocked,
                    if details.is_empty() { "" } else { "\n\nRoot blocked task(s):\n" },
                    details
                )));
            }
            return Ok(ControlPlaneDecision::Complete);
        }

        if counts.active > 0 {
            self.no_progress_cycles = 0;
        } else if self.previous_counts == Some(counts) {
            self.no_progress_cycles += 1;
        } else {
            self.no_progress_cycles = 0;
        }
        self.previous_counts = Some(counts);

        if self.no_progress_cycles >= self.cfg.max_no_progress_cycles {
            let hint = match last_dispatch_failure {
                Some(msg) => format!(" Last dispatch failure: {}", msg),
                None => String::new(),
            };
            let stalled = diagnose();
            if stalled.disposition == StallDisposition::WaitingForApproval
                || (stalled.disposition == StallDisposition::Unknown && counts.waiting_approval > 0)
            {
                self.no_progress_cycles = 0;
                return Ok(ControlPlaneDecision::Continue);
            }
            let diagnosis = if stalled.lines.is_empty() {
                String::new()
            } else {
                format!(
                    "\n\nDispatch diagnosis:\n{}\n",
                    stalled
                        .lines
                        .iter()
                        .map(|line| format!("  - {}", line))
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            };
            if stalled.disposition == StallDisposition::Blocked {
                let blocking_diagnosis = stalled
                    .lines
                    .iter()
                    .map(|line| format!("  - {line}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err(MaccError::Validation(format!(
                    "Coordinator cannot continue: all remaining tasks are blocked by a recorded cause or cannot resume in their retained worktree.\n\nBlocking diagnosis:\n{}\nInspect the blocked task, fix its recorded cause, then retry the coordinator.",
                    blocking_diagnosis
                )));
            }
            return Err(MaccError::Validation(format!(
                "Coordinator made no progress for {} cycles (todo={}, active={}, blocked={}).{}{}\nInspect the task causes with `macc coordinator status` and the dispatch log with `macc logs tail --component coordinator`.",
                self.no_progress_cycles, counts.todo, counts.active, counts.blocked, hint, diagnosis
            )));
        }

        if let Some(timeout) = self.cfg.timeout {
            if !(counts.waiting_approval > 0 && counts.active == 0)
                && self.started.elapsed() >= timeout
            {
                return Err(MaccError::Validation(format!(
                    "Coordinator run timed out after {} seconds. Run `macc coordinator status` and `macc logs tail --component coordinator`.",
                    timeout.as_secs()
                )));
            }
        }

        Ok(ControlPlaneDecision::Continue)
    }
}

pub async fn run_control_plane<B: ControlPlaneBackend + ?Sized>(
    backend: &mut B,
    cfg: ControlPlaneLoopConfig,
) -> Result<()> {
    let mut controller = CoordinatorRunController::new(cfg);
    let mut cycle: usize = 0;
    let mut consecutive_transient_errors: usize = 0;
    const MAX_TRANSIENT_ERRORS: usize = 5;
    loop {
        cycle += 1;
        match run_control_plane_cycle(backend, &mut controller, cycle).await {
            Ok(ControlPlaneDecision::Continue) => {
                consecutive_transient_errors = 0;
                backend.sleep_between_cycles().await?;
            }
            Ok(ControlPlaneDecision::Complete) => return Ok(()),
            Err(err) if err.is_transient() => {
                consecutive_transient_errors += 1;
                tracing::warn!(
                    cycle,
                    consecutive = consecutive_transient_errors,
                    "control plane cycle failed with transient error, will retry: {}",
                    err
                );
                if consecutive_transient_errors >= MAX_TRANSIENT_ERRORS {
                    return Err(err);
                }
                // Wait before retrying to give the system time to recover.
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Pause for conflicts that require editing the candidate or preserving local files.
fn is_operator_blocked_merge(reason: &str) -> bool {
    reason.starts_with("failure:local_merge step=merge")
        || reason.starts_with("failure:local_merge step=publish reason=base_checked_out_dirty ")
        || reason.starts_with("failure:local_merge step=publish reason=generated_task_files ")
}

async fn run_control_plane_cycle<B: ControlPlaneBackend + ?Sized>(
    backend: &mut B,
    controller: &mut CoordinatorRunController,
    cycle: usize,
) -> std::result::Result<ControlPlaneDecision, MaccError> {
    backend.on_cycle_start(cycle).await?;

    if let Some((task_id, reason)) = backend.monitor_active_jobs().await? {
        backend.on_integrity_pause(&task_id, &reason).await?;
    }
    if let Some((task_id, reason)) = backend.monitor_merge_jobs().await? {
        backend.on_blocked_merge(&task_id, &reason).await?;
    }

    let advance = backend.advance_tasks().await?;

    if let Some((task_id, reason)) = backend.monitor_active_jobs().await? {
        backend.on_integrity_pause(&task_id, &reason).await?;
    }
    if let Some((task_id, reason)) = backend
        .monitor_merge_jobs()
        .await?
        .or_else(|| advance.blocked_merge.clone())
    {
        backend.on_blocked_merge(&task_id, &reason).await?;
    }

    let dispatched = backend.dispatch_ready_tasks().await?;

    if let Some((task_id, reason)) = backend.monitor_merge_jobs().await? {
        backend.on_blocked_merge(&task_id, &reason).await?;
    }

    let counts = backend.on_cycle_end(cycle, &advance, dispatched).await?;
    if let Some(_reason) = backend.should_terminate_run(&counts) {
        // This is a planned stop (e.g. dispatch limit reached), not a failure.
        // The dispatch_limit_reached event was already emitted by the dispatcher.
        // Returning Complete causes an exit code 0 so the TUI shows a green
        // "finished" message instead of a red error overlay.
        return Ok(ControlPlaneDecision::Complete);
    }
    let last_fail = backend.last_dispatch_failure();
    if counts.active == 0
        && counts.todo > 0
        && (backend.waiting_for_tools() || backend.waiting_for_resources())
    {
        controller.no_progress_cycles = 0;
        controller.previous_counts = None;
    }
    controller.on_cycle_counts_with(counts, last_fail.as_deref(), || backend.diagnose_stall())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrdRunScope {
    Standalone,
    QueueEntry,
}

struct NativeControlPlaneBackend<'a> {
    scope: PrdRunScope,
    run_id: &'a str,
    epoch: i64,
    repo_root: &'a Path,
    canonical: &'a CanonicalConfig,
    coordinator: Option<&'a CoordinatorConfig>,
    env_cfg: &'a crate::coordinator::types::CoordinatorEnvConfig,
    logger: Option<&'a dyn CoordinatorLog>,
    prd_file: PathBuf,
    run_state: CoordinatorRunState,
    phase_runner_max_attempts: usize,
    coordinator_tool_override: Option<String>,
    phase_timeout_seconds: usize,
    ghost_heartbeat_grace_seconds: i64,
    last_logged_counts: Option<CoordinatorCounts>,
    last_cycle_progressed: bool,
    /// Stops the run when one task keeps recording the same failure.
    loop_breaker: crate::coordinator::loop_breaker::LoopBreaker,
    /// Timestamp of the last coordinator-alive heartbeat event emitted to SQLite.
    /// Used to throttle periodic heartbeats to once every 30 seconds so that
    /// viewer TUIs always see recent activity even while performers are running.
    last_sqlite_heartbeat_at: Option<std::time::Instant>,
    /// When the current cycle began, used to measure how long the previous one
    /// took. See [`Self::effective_ghost_grace_seconds`].
    cycle_started_at: Option<std::time::Instant>,
    /// Duration of the previous cycle, in seconds.
    ///
    /// Liveness is judged by how long ago a performer last sent a heartbeat --
    /// but that age only means "the performer went quiet" if the coordinator was
    /// actually listening. When a cycle runs long (several performers saturating
    /// the machine will do it), every heartbeat ages by that whole stall without
    /// anything having gone wrong.
    last_cycle_seconds: i64,
}

/// Heartbeat grace, widened by however long the previous control-plane cycle
/// took.
///
/// A heartbeat's age is only evidence about the performer if the coordinator
/// was in a position to receive one. Whenever the loop runs long -- and it does,
/// routinely, when several performers saturate the machine -- every heartbeat
/// ages by that whole stall without anything having gone wrong. Judging
/// liveness against a wall clock the loop cannot keep up with is how a performer
/// that finished normally gets reclaimed, taking its worktree (and the pointer
/// to its commits) with it.
///
/// Widening by the observed stall means a cycle that overran the configured
/// grace performs, in effect, no ghost detection that round -- the intended
/// behaviour -- while a performer that has genuinely been silent for longer than
/// grace *plus* the stall is still caught. Skipping outright would let a
/// persistently slow coordinator never reclaim anything at all.
///
/// A non-positive configured grace means the operator disabled the heartbeat
/// test entirely; the PID check then stands alone and there is nothing to widen.
pub(crate) fn ghost_grace_with_stall(
    configured_grace_seconds: i64,
    last_cycle_seconds: i64,
) -> i64 {
    if configured_grace_seconds <= 0 {
        return configured_grace_seconds;
    }
    configured_grace_seconds.saturating_add(last_cycle_seconds.max(0))
}

impl NativeControlPlaneBackend<'_> {
    /// Feed this cycle's new events to the loop breaker; a trip stops the run
    /// with an explicit error, which the supervisor treats as an incident.
    fn check_loop_breaker(&mut self) -> Result<()> {
        let paths = crate::ProjectPaths::from_root(self.repo_root);
        let storage_paths =
            crate::coordinator_storage::CoordinatorStoragePaths::from_project_paths(&paths);
        if !storage_paths.sqlite_path.exists() {
            return Ok(());
        }
        let sqlite = crate::coordinator_storage::SqliteStorage::new(storage_paths);
        if self.loop_breaker.cursor().is_none() {
            let latest = sqlite.latest_event_cursor()?;
            self.loop_breaker.start_after(latest);
            return Ok(());
        }
        let events =
            sqlite.load_events_after(self.loop_breaker.cursor().unwrap_or_default(), 2000)?;
        let now = chrono::Utc::now().timestamp();
        if let Some(trip) = self.loop_breaker.observe(&events, now) {
            let reason = trip.reason();
            let _ = crate::coordinator::helpers::append_coordinator_event_with_severity(
                self.repo_root,
                EventKind::LoopBreakerTripped,
                &trip.task_id,
                "run",
                "E901",
                &reason,
                "error",
            );
            return Err(MaccError::Validation(reason));
        }
        Ok(())
    }

    fn enter_stage(&self, stage: &str) -> Result<()> {
        use crate::coordinator::tick_progress::{enter, Activity};
        let activity = self
            .run_state
            .phase_job
            .as_ref()
            .filter(|job| !job.is_finished())
            .map(|job| Activity {
                task: job.task.id.clone(),
                phase: job.mode.into(),
                worker: job.task.worktree_path().map(str::to_owned),
            })
            .or_else(|| {
                self.run_state.active_jobs.keys().min().map(|id| Activity {
                    task: id.clone(),
                    phase: "dev".into(),
                    worker: None,
                })
            });
        enter(self.repo_root, self.run_id, self.epoch, stage, activity)
    }

    fn effective_ghost_grace_seconds(&self) -> i64 {
        ghost_grace_with_stall(self.ghost_heartbeat_grace_seconds, self.last_cycle_seconds)
    }
}

#[async_trait]
impl ControlPlaneBackend for NativeControlPlaneBackend<'_> {
    fn waiting_for_tools(&self) -> bool {
        crate::coordinator::control_plane::waiting_for_tools_native(
            self.repo_root,
            self.canonical,
            self.coordinator,
            self.env_cfg,
            &self.run_state,
        )
    }
    async fn on_cycle_start(&mut self, _cycle: usize) -> Result<()> {
        self.enter_stage("cycle setup")?;
        for (_, seen) in self.run_state.resource_waits.values_mut() {
            *seen = false;
        }
        if self
            .coordinator
            .and_then(|c| c.decisions.as_ref())
            .is_some_and(|p| p.enabled)
            && !crate::coordinator::decisions::policy(self.repo_root)?.enabled
        {
            return Err(MaccError::Validation("Decision management was disabled during this run; stopping before more work or merges. Resume only after reviewing the policy change.".into()));
        }
        // Measure the previous cycle before starting this one, so ghost
        // detection can tell "the performer stopped" apart from "we stopped
        // looking".
        let now = std::time::Instant::now();
        if let Some(started) = self.cycle_started_at.replace(now) {
            self.last_cycle_seconds = now.duration_since(started).as_secs() as i64;
        }

        let storage_paths = crate::coordinator_storage::CoordinatorStoragePaths::from_project_paths(
            &crate::ProjectPaths::from_root(self.repo_root),
        );
        let sqlite = crate::coordinator_storage::SqliteStorage::new(storage_paths);

        // Observe operator cooldown changes (including clears) without restarting the run.
        self.run_state.throttle_registry = sqlite.load_throttle_registry()?;

        {
            // Serialize heartbeat publication with the watchdog's final read and signal.
            let _guard = crate::coordinator::tick_progress::lock(self.repo_root)?;
            sqlite.record_tick(self.run_id, self.epoch)?;
        }

        if let Ok(Some(ctrl)) = sqlite.get_coordinator_control() {
            if ctrl.mode == "force_stopping" {
                if let Some(log) = self.logger {
                    let _ = log
                        .note("- Force stop requested. Terminating all performers...".to_string());
                }

                if let Some(mut job) = self.run_state.phase_job.take() {
                    job.cancel_and_wait().await;
                }
                let grace = Duration::from_secs(ctrl.force_grace_seconds.unwrap_or(10));
                for (task_id, _) in terminate_active_jobs(&self.run_state, false, grace)? {
                    crate::coordinator::helpers::append_coordinator_event_with_severity(
                        self.repo_root,
                        EventKind::TaskBlocked,
                        &task_id,
                        "dev",
                        "aborted_by_operator",
                        "Task aborted by operator force-stop",
                        "warning",
                    )?;
                }

                if ctrl.cleanup_after_force.unwrap_or(false) {
                    if let Some(log) = self.logger {
                        let _ = log.note(
                            "- Cleaning worktrees as requested by force cleanup...".to_string(),
                        );
                    }
                    let _ = crate::service::worktree::remove_all_worktrees(self.repo_root, true);
                    let _ = crate::prune_worktrees(self.repo_root);
                }

                let mut stopped_ctrl = ctrl.clone();
                stopped_ctrl.mode = "stopped".to_string();
                let _ = sqlite.set_coordinator_control(&stopped_ctrl);

                return Err(MaccError::Validation(
                    "force stopped by operator".to_string(),
                ));
            } else if ctrl.mode == "draining" {
                let registry = crate::coordinator::state::coordinator_state_registry_load(
                    self.repo_root,
                    &std::collections::BTreeMap::new(),
                )?;
                let active_draining_tasks_left = crate::coordinator::drain::has_pending(
                    ctrl.drain_snapshot_json.as_deref(),
                    &registry,
                    !self.run_state.active_jobs.is_empty()
                        || !self.run_state.active_merge_jobs.is_empty()
                        || self.run_state.phase_job.is_some(),
                )?;
                if !active_draining_tasks_left {
                    if let Some(log) = self.logger {
                        let _ = log.note(
                            "- All active drain tasks completed. Draining complete.".to_string(),
                        );
                    }
                    let mut stopped_ctrl = ctrl.clone();
                    stopped_ctrl.mode = "stopped".to_string();
                    let _ = sqlite.set_coordinator_control(&stopped_ctrl);

                    return Err(MaccError::Validation("draining complete".to_string()));
                }
            } else if ctrl.mode == "graceful_stopping"
                && self.run_state.active_jobs.is_empty()
                && self.run_state.active_merge_jobs.is_empty()
                && self.run_state.phase_job.is_none()
            {
                if let Some(log) = self.logger {
                    let _ = log.note("- Graceful stopping completed. Exiting.".to_string());
                }
                let mut stopped_ctrl = ctrl.clone();
                stopped_ctrl.mode = "stopped".to_string();
                let _ = sqlite.set_coordinator_control(&stopped_ctrl);

                return Err(MaccError::Validation("graceful stop complete".to_string()));
            }
        }

        // Emit a periodic coordinator-alive heartbeat so viewer TUIs always
        // see recent activity even while performers are long-running.
        // Throttled to once every 30 seconds.
        const HEARTBEAT_INTERVAL_SECS: u64 = 30;
        let should_emit_heartbeat = self
            .last_sqlite_heartbeat_at
            .map(|last| last.elapsed().as_secs() >= HEARTBEAT_INTERVAL_SECS)
            .unwrap_or(true);
        if should_emit_heartbeat {
            let _ = crate::coordinator::helpers::append_coordinator_event_with_severity(
                self.repo_root,
                EventKind::CoordinatorHeartbeat,
                "",
                "run",
                "ok",
                "coordinator is running",
                "info",
            );
            self.last_sqlite_heartbeat_at = Some(std::time::Instant::now());
        }

        self.enter_stage(crate::coordinator::tick_progress::recovery::SYNC)?;
        crate::coordinator::tick_progress::recovery::scoped(
            self.repo_root,
            self.run_id,
            self.epoch,
            || {
                crate::coordinator::control_plane::sync_registry_from_prd_native(
                    self.repo_root,
                    &self.prd_file,
                    self.logger,
                )
            },
        )?;
        let logger = self.logger;
        self.enter_stage("clean integrated branches")?;
        let _ = process_branch_cleanup_queue(
            self.repo_root,
            |event_type, task_id, phase, status, message, severity| {
                let _ = crate::coordinator::helpers::append_coordinator_event_with_severity(
                    self.repo_root,
                    event_type,
                    task_id,
                    phase,
                    status,
                    message,
                    severity,
                );
            },
            Some(move |msg| {
                if let Some(log) = logger {
                    let _ = log.note(msg);
                }
            }),
        )?;
        self.enter_stage("recover worker state")?;
        crate::coordinator_storage::performer_outbox::drain(self.repo_root)?;
        let grace = self.effective_ghost_grace_seconds();
        // Logged when the widened grace changes, not on every cycle.
        static LAST_LOGGED_GRACE: std::sync::atomic::AtomicI64 =
            std::sync::atomic::AtomicI64::new(0);
        let previous_grace = LAST_LOGGED_GRACE.swap(grace, std::sync::atomic::Ordering::Relaxed);
        if grace > self.ghost_heartbeat_grace_seconds && grace != previous_grace {
            if let Some(log) = self.logger {
                let _ = log.note(format!(
                    "- Ghost grace widened to {}s (configured {}s + {}s spent in the previous cycle)",
                    grace, self.ghost_heartbeat_grace_seconds, self.last_cycle_seconds
                ));
            }
        }
        let cleaned = if let Some(log) = self.logger {
            let note = |line: String| {
                let _ = log.note(line);
            };
            cleanup_dead_runtime_tasks(self.repo_root, "run-cycle", grace, Some(&note))?
        } else {
            cleanup_dead_runtime_tasks(self.repo_root, "run-cycle", grace, None)?
        };
        if cleaned > 0 {
            if let Some(log) = self.logger {
                let _ = log.note(format!("- Runtime cleanup fixed {} ghost task(s)", cleaned));
            }
        }
        Ok(())
    }

    async fn monitor_active_jobs(&mut self) -> Result<Option<(String, String)>> {
        self.enter_stage("monitor performers")?;
        crate::coordinator::control_plane::monitor_active_jobs_native(
            self.repo_root,
            self.env_cfg,
            self.coordinator,
            &mut self.run_state,
            self.phase_runner_max_attempts,
            self.phase_timeout_seconds,
            self.logger,
        )
        .await
    }

    async fn monitor_merge_jobs(&mut self) -> Result<Option<(String, String)>> {
        self.enter_stage("monitor merges")?;
        crate::coordinator::control_plane::monitor_merge_jobs_native(
            self.repo_root,
            self.env_cfg,
            self.coordinator,
            &mut self.run_state,
            self.logger,
        )
        .await
    }

    async fn on_blocked_merge(&mut self, task_id: &str, reason: &str) -> Result<()> {
        self.enter_stage("merge recovery")?;
        if reason.contains("Decision control:") {
            let mut registry = crate::coordinator::decisions::registry(self.repo_root)?;
            if let Some(task) = registry.find_task_mut(task_id) {
                let repairs = task
                    .task_runtime
                    .extra
                    .get("decision_merge_repairs")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                if reason.contains("DM_REPAIR") && repairs < 3 {
                    task.set_workflow_state(WorkflowState::ChangesRequested);
                    task.task_runtime
                        .extra
                        .insert("decision_merge_repair".into(), serde_json::json!(true));
                    task.task_runtime.extra.insert(
                        "decision_merge_repairs".into(),
                        serde_json::json!(repairs + 1),
                    );
                } else {
                    task.set_workflow_state(WorkflowState::Blocked);
                }
                task.task_runtime.set_status(RuntimeStatus::Idle);
                task.task_runtime
                    .set_last_error_details("DM_CONTEXT", "decisions", reason);
                task.task_runtime.merge_result_pending = Some(false);
            }
            crate::coordinator::state::coordinator_state_registry_save(
                self.repo_root,
                &std::collections::BTreeMap::new(),
                &registry.to_value()?,
            )?;
            return Ok(());
        }
        if !is_operator_blocked_merge(reason) {
            // Transient failure (e.g. precheck_clean, timeout, verify_branch).
            // Do not kill other running performers or enter the operator-wait
            // loop — just resume the task immediately so the merge is retried
            // in the next advance cycle.  A short sleep lets any transient git
            // or filesystem state settle before the retry.
            if let Some(log) = self.logger {
                let _ = log.note(format!(
                    "- Merge retry pending task={} reason={} (transient; retrying next cycle)",
                    task_id, reason
                ));
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            resume_paused_task_merge(self.repo_root, task_id)?;
            return Ok(());
        }

        // Actual merge conflict — pause all other performers and wait for
        // an operator to resolve the conflict before continuing.
        for (tid, pid) in terminate_active_jobs(&self.run_state, true, Duration::ZERO)? {
            if let Some(log) = self.logger {
                let _ = log.note(format!("- Sent TERM to active task={} pid={}", tid, pid));
            }
        }
        if let Some(mut job) = self.run_state.phase_job.take() {
            job.cancel_and_wait().await;
        }
        self.run_state.merge_join_set.abort_all();
        self.run_state.active_merge_jobs.clear();
        set_task_paused_for_merge(self.repo_root, task_id, reason)?;
        write_coordinator_pause_file(self.repo_root, task_id, "merge", reason)?;
        if let Some(log) = self.logger {
            let _ = log.note(format!(
                "- Run paused task={} phase=merge reason={}",
                task_id, reason
            ));
        }
        loop {
            crate::coordinator::control::drain(
                self.repo_root,
                self.env_cfg,
                self.coordinator,
                &mut self.run_state,
            );
            if !coordinator_pause_file_path(self.repo_root).exists() {
                if let Some(log) = self.logger {
                    let _ = log.note("- Resume signal received; continuing run loop".to_string());
                }
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        resume_paused_task_merge(self.repo_root, task_id)?;
        let _ = clear_coordinator_pause_file(self.repo_root)?;
        Ok(())
    }

    async fn on_integrity_pause(&mut self, task_id: &str, reason: &str) -> Result<()> {
        self.enter_stage("integrity pause")?;
        if let Some(mut job) = self.run_state.phase_job.take() {
            job.cancel_and_wait().await;
        }
        write_coordinator_pause_file(self.repo_root, task_id, "dev", reason)?;
        if let Some(log) = self.logger {
            let _ = log.note(format!(
                "- Run paused task={} phase=dev reason=integrity_guard detail={}",
                task_id, reason
            ));
        }
        loop {
            crate::coordinator::control::drain(
                self.repo_root,
                self.env_cfg,
                self.coordinator,
                &mut self.run_state,
            );
            if !coordinator_pause_file_path(self.repo_root).exists() {
                if let Some(log) = self.logger {
                    let _ = log.note("- Resume signal received; continuing run loop".to_string());
                }
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        // Unlike on_blocked_merge, deliberately do NOT requeue the task here.
        // The task remains in its failed/needs-review state -- the operator
        // must take an explicit recovery action (retry, accept, or abandon)
        // rather than have the coordinator silently resume dispatching work
        // against a worktree with unresolved integrity risk.
        let _ = clear_coordinator_pause_file(self.repo_root)?;
        Ok(())
    }

    async fn advance_tasks(&mut self) -> Result<AdvanceResult> {
        self.enter_stage("advance phases")?;
        crate::coordinator::control_plane::advance_tasks_native(
            self.repo_root,
            self.env_cfg,
            self.coordinator,
            self.coordinator_tool_override.as_deref(),
            self.phase_runner_max_attempts,
            &mut self.run_state,
            self.logger,
        )
        .await
    }

    async fn dispatch_ready_tasks(&mut self) -> Result<usize> {
        self.enter_stage("dispatch workers")?;
        crate::coordinator::control_plane::dispatch_ready_tasks_native(
            self.repo_root,
            self.canonical,
            self.coordinator,
            self.env_cfg,
            &self.prd_file,
            &mut self.run_state,
            self.logger,
        )
        .await
    }

    async fn on_cycle_end(
        &mut self,
        _cycle: usize,
        advance: &AdvanceResult,
        dispatched: usize,
    ) -> Result<CoordinatorCounts> {
        self.enter_stage("refresh decisions and queue")?;
        self.run_state.resource_waits.retain(|_, (_, seen)| *seen);
        self.last_cycle_progressed = advance.progressed || dispatched > 0;
        let mut snapshot = crate::coordinator::state::coordinator_state_snapshot(
            self.repo_root,
            &std::collections::BTreeMap::new(),
        )?;
        if crate::coordinator::decisions::refresh_waits(self.repo_root, &mut snapshot.registry)? {
            crate::coordinator::state::coordinator_state_registry_save(
                self.repo_root,
                &std::collections::BTreeMap::new(),
                &snapshot.registry.to_value()?,
            )?;
        }
        let (total, todo, active, blocked, merged) = snapshot.registry.counts();
        let counts = CoordinatorCounts {
            total,
            todo,
            active: if self.run_state.phase_job.is_some() || !self.run_state.active_jobs.is_empty()
            {
                active.max(1)
            } else {
                active
            },
            blocked,
            merged,
            waiting_approval: crate::coordinator::decisions::human_wait_count(&snapshot.registry),
        };
        // An open intervention normally keeps the engine waiting for input. A
        // queue may instead preserve this entry and dispatch independent work.
        if self.scope == PrdRunScope::QueueEntry
            && counts.active == 0
            && counts.waiting_approval > 0
            && self.run_state.active_merge_jobs.is_empty()
            && !self.last_cycle_progressed
            && self.should_terminate_run(&counts).is_none()
            && snapshot.registry.tasks.iter().any(|task| {
                crate::coordinator::phase_diagnostics::blocked_decision_id(task).is_some()
            })
        {
            if let Some(cfg) = self.coordinator.filter(|cfg| cfg.prd_files.len() > 1) {
                if let Some(target) = crate::prd_queue::load(self.repo_root)?
                    .next_after_wait_with_registry(self.repo_root, cfg, &snapshot.registry)?
                {
                    return Err(MaccError::Validation(format!(
                        "Coordinator cannot continue: this PRD awaits an external prerequisite. Eligible work is available in {}.", target.path
                    )));
                }
            }
        }
        self.last_logged_counts = Some(counts);
        self.check_loop_breaker()?;
        Ok(counts)
    }

    async fn sleep_between_cycles(&mut self) -> Result<()> {
        let ms = if self.last_cycle_progressed {
            500
        } else {
            2000
        };
        self.run_state
            .wait_for_activity(Duration::from_millis(ms))
            .await;
        Ok(())
    }

    fn should_terminate_run(&self, counts: &CoordinatorCounts) -> Option<String> {
        let cfg = CanonicalCoordinatorConfigResolved::resolve(self.coordinator);
        let max_dispatch_total = self.env_cfg.max_dispatch.unwrap_or(cfg.max_dispatch);
        if max_dispatch_total > 0
            && self.run_state.dispatched_total_run >= max_dispatch_total
            && counts.active == 0
            && self.run_state.active_jobs.is_empty()
            && self.run_state.active_merge_jobs.is_empty()
            && self.run_state.phase_job.is_none()
        {
            return Some(format!(
                "Coordinator stopped: dispatch limit reached (dispatched={}, max_dispatch={}). \
                 Remaining: todo={}, merged={}. Restart the coordinator to continue.",
                self.run_state.dispatched_total_run, max_dispatch_total, counts.todo, counts.merged,
            ));
        }
        None
    }

    fn waiting_for_resources(&self) -> bool {
        !self.run_state.resource_waits.is_empty()
    }
    fn last_dispatch_failure(&self) -> Option<String> {
        self.run_state.last_dispatch_failure.clone()
    }

    fn diagnose_stall(&self) -> StallDiagnosis {
        crate::coordinator::control_plane::diagnose_stall_native(
            self.repo_root,
            self.canonical,
            self.coordinator,
            self.env_cfg,
            &self.run_state,
        )
    }
}

pub fn resolve_storage_mode(
    env_cfg: &crate::coordinator::types::CoordinatorEnvConfig,
    coordinator: Option<&CoordinatorConfig>,
) -> Result<CoordinatorStorageMode> {
    let cfg = CanonicalCoordinatorConfigResolved::resolve(coordinator);
    let raw = env_cfg
        .storage_mode
        .clone()
        .unwrap_or_else(|| cfg.storage_mode.clone());
    raw.parse::<CoordinatorStorageMode>()
        .map_err(MaccError::Validation)
}

pub fn sync_storage_with_startup_reconcile(
    project_paths: &crate::ProjectPaths,
    storage_mode: CoordinatorStorageMode,
    json_compat: bool,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<()> {
    if storage_mode == CoordinatorStorageMode::Json {
        return Ok(());
    }
    let imported = coordinator_storage_bootstrap_sqlite_from_json(project_paths)?;
    if imported {
        if let Some(log) = logger {
            let _ = log.note("- Storage bootstrap: imported JSON snapshot into SQLite".to_string());
        }
    }
    if json_compat {
        coordinator_storage_export_sqlite_to_json(project_paths)?;
    }
    Ok(())
}

pub async fn run_native_control_plane(
    repo_root: &Path,
    canonical: &CanonicalConfig,
    coordinator: Option<&CoordinatorConfig>,
    env_cfg: &crate::coordinator::types::CoordinatorEnvConfig,
    logger: Option<&dyn CoordinatorLog>,
) -> Result<()> {
    let _decision_controller = crate::coordinator::decisions::controller_lock(repo_root)?;
    crate::coordinator::decisions::recover(repo_root)?;
    let _queue_lock = crate::fs_lock::AdvisoryLock::acquire(
        &repo_root.join(".macc/state/prd-queue.lock"),
        std::time::Duration::ZERO,
        "coordinator PRD queue",
    )?;
    if let Some(explicit) = env_cfg.prd.as_deref() {
        crate::prd_queue::require_active_scope(repo_root, explicit)?;
    }
    if env_cfg.prd.is_some() || coordinator.is_none_or(|c| c.prd_files.is_empty()) {
        return run_single_prd_control_plane(
            repo_root,
            canonical,
            coordinator,
            env_cfg,
            logger,
            PrdRunScope::Standalone,
        )
        .await;
    }
    crate::prd_queue::run(repo_root, canonical, coordinator.unwrap(), env_cfg, logger).await
}

pub(crate) async fn run_single_prd_control_plane(
    repo_root: &Path,
    canonical: &CanonicalConfig,
    coordinator: Option<&CoordinatorConfig>,
    env_cfg: &crate::coordinator::types::CoordinatorEnvConfig,
    logger: Option<&dyn CoordinatorLog>,
    scope: PrdRunScope,
) -> Result<()> {
    crate::o2::activation::require_ready(repo_root)?;
    crate::service::preparation::require_ready_for_run(repo_root, env_cfg)?;
    let cfg = CanonicalCoordinatorConfigResolved::resolve(coordinator);
    let run_id = if let Ok(existing) = std::env::var("COORDINATOR_RUN_ID") {
        let trimmed = existing.trim();
        if trimmed.is_empty() {
            let generated = format!(
                "run-{}-{}",
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
                std::process::id()
            );
            std::env::set_var("COORDINATOR_RUN_ID", &generated);
            generated
        } else {
            trimmed.to_string()
        }
    } else {
        let generated = format!(
            "run-{}-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
            std::process::id()
        );
        std::env::set_var("COORDINATOR_RUN_ID", &generated);
        generated
    };

    let storage_paths = crate::coordinator_storage::CoordinatorStoragePaths::from_project_paths(
        &crate::ProjectPaths::from_root(repo_root),
    );
    let sqlite = crate::coordinator_storage::SqliteStorage::new(storage_paths.clone());

    // Register coordinator run and seed control mode
    let last_run = sqlite.get_active_coordinator_run().unwrap_or(None);
    let max_epoch = {
        if let Ok(conn) = rusqlite::Connection::open(&sqlite.paths.sqlite_path) {
            let _ = sqlite.init_schema(&conn);
            conn.query_row(
                "SELECT COALESCE(MAX(epoch), 0) FROM coordinator_runs",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0)
        } else {
            0
        }
    };
    let next_epoch = max_epoch + 1;
    std::env::set_var("COORDINATOR_EPOCH", next_epoch.to_string());
    if let Some(mut prev) = last_run {
        if (prev.status == "running" || prev.status == "draining")
            && crate::coordinator::helpers::is_pid_running(prev.pid)
            && prev.pid != std::process::id() as i64
        {
            return Err(MaccError::Coordinator {
                code: crate::coordinator::error_normalizer::E410_COORDINATOR_LEASE_CONFLICT,
                message: format!(
                    "Lease conflict: coordinator is already running on host {} under PID {}",
                    prev.hostname, prev.pid
                ),
            });
        }
        prev.status = "crashed".to_string();
        prev.stopped_at = Some(chrono::Utc::now().to_rfc3339());
        prev.stop_reason = Some("coordinator process crashed or exited uncleanly".to_string());
        let _ = sqlite.upsert_coordinator_run(&prev);
    }
    let hostname = std::env::var("HOSTNAME").unwrap_or_else(|_| {
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".to_string())
    });
    let current_run = crate::coordinator_storage::CoordinatorRun {
        run_id: run_id.clone(),
        pid: std::process::id() as i64,
        hostname,
        started_at: chrono::Utc::now().to_rfc3339(),
        last_tick_at: Some(chrono::Utc::now().to_rfc3339()),
        stopped_at: None,
        status: "running".to_string(),
        epoch: next_epoch,
        version: env!("CARGO_PKG_VERSION").to_string(),
        stop_reason: None,
    };
    sqlite.upsert_coordinator_run(&current_run)?;
    crate::coordinator::tick_progress::enter(
        repo_root,
        &run_id,
        next_epoch,
        crate::coordinator::tick_progress::recovery::STARTUP,
        None,
    )?;

    let _ = sqlite.set_coordinator_control(&crate::coordinator_storage::CoordinatorControl {
        mode: "running".to_string(),
        requested_at: Some(chrono::Utc::now().to_rfc3339()),
        requested_by: Some("system".to_string()),
        drain_snapshot_json: None,
        force_grace_seconds: Some(10),
        cleanup_after_force: Some(false),
        reason: None,
    });

    // Clear any stale pause file left by a previous crash so clients don't
    // show a spurious "paused" banner while this run is actively running.
    let _ = clear_coordinator_pause_file(repo_root);

    let _ = crate::coordinator::helpers::append_coordinator_event_with_severity(
        repo_root,
        EventKind::CommandStart,
        "-",
        "run",
        "started",
        &format!("Coordinator run started (run_id={})", run_id),
        "info",
    );

    let prd_file = env_cfg
        .prd
        .as_ref()
        .map(PathBuf::from)
        .or_else(|| cfg.prd_file.clone().map(PathBuf::from))
        .unwrap_or_else(|| repo_root.join("prd.json"));
    if !prd_file.exists() {
        return Err(MaccError::Validation(format!(
            "Coordinator PRD file not found: {}. Configure `automation.coordinator.prd_file` or pass `--prd`.",
            prd_file.display()
        )));
    }

    let phase_runner_max_attempts = env_cfg
        .phase_runner_max_attempts
        .unwrap_or(cfg.phase_runner_max_attempts)
        .max(1);
    let coordinator_tool_override = env_cfg
        .coordinator_tool
        .clone()
        .or_else(|| cfg.coordinator_tool.clone())
        .or_else(|| {
            // Auto-resolve: pick the first enabled tool from tool_priority,
            // or fall back to the first enabled tool overall.  This ensures a
            // single coordinator performer tool for all review/fix
            // phases, preventing different tasks from using different tools.
            let enabled = &canonical.tools.enabled;
            // CLI --tool-priority or config tool_priority
            let priority: Vec<String> = env_cfg
                .tool_priority
                .as_ref()
                .map(|csv| {
                    csv.split(',')
                        .map(|v| v.trim().to_string())
                        .filter(|v| !v.is_empty())
                        .collect()
                })
                .or_else(|| {
                    if cfg.tool_priority.is_empty() {
                        None
                    } else {
                        Some(cfg.tool_priority.clone())
                    }
                })
                .unwrap_or_default();
            priority
                .iter()
                .find(|t| enabled.contains(t))
                .cloned()
                .or_else(|| enabled.first().cloned())
        });
    if let Some(log) = logger {
        if let Some(ref tool) = coordinator_tool_override {
            let _ = log.note(format!("- Coordinator tool: {}", tool));
        }
    }
    let max_review_cycles = env_cfg.max_review_cycles.or(cfg.max_review_cycles);
    if let Some(log) = logger {
        match max_review_cycles {
            Some(n) => {
                let _ = log.note(format!("- Maximum reviews per task: {}", n));
            }
            None => {
                let _ = log.note("- Maximum reviews per task: unlimited".to_string());
            }
        }
    }

    let phase_timeout_seconds = env_cfg
        .stale_in_progress_seconds
        .unwrap_or(cfg.stale_in_progress_seconds);
    let ghost_heartbeat_grace_seconds = env_cfg
        .ghost_heartbeat_grace_seconds
        .unwrap_or(cfg.ghost_heartbeat_grace_seconds);

    let json_compat = env_cfg.json_compat.unwrap_or(cfg.json_compat);

    let storage_paths = crate::ProjectPaths::from_root(repo_root);
    let storage_mode = crate::coordinator_storage::CoordinatorReader::configured(
        &storage_paths,
        coordinator,
        env_cfg,
    )?
    .mode;
    sync_storage_with_startup_reconcile(&storage_paths, storage_mode, json_compat, logger)?;
    crate::coordinator::tick_progress::recovery::scoped(repo_root, &run_id, next_epoch, || {
        crate::coordinator::delivery_evidence::reconcile_before_dispatch(
            repo_root,
            &prd_file,
            coordinator,
            env_cfg,
            logger,
        )
    })?;
    crate::coordinator_storage::performer_outbox::drain(repo_root)?;
    let startup_cleaned = if let Some(log) = logger {
        let note = |line: String| {
            let _ = log.note(line);
        };
        cleanup_dead_runtime_tasks(
            repo_root,
            "run-startup",
            ghost_heartbeat_grace_seconds,
            Some(&note),
        )?
    } else {
        cleanup_dead_runtime_tasks(
            repo_root,
            "run-startup",
            ghost_heartbeat_grace_seconds,
            None,
        )?
    };
    if startup_cleaned > 0 {
        if let Some(log) = logger {
            let _ = log.note(format!(
                "- Startup runtime cleanup fixed {} ghost task(s)",
                startup_cleaned
            ));
        }
    }

    // Reset sessions that are stuck "active" because a performer exited without
    // its EXIT trap (SIGKILL, OOM, host crash). 1800 s matches the shell-side
    // SESSION_LEASE_TTL_SECONDS default in performer_lib.sh.
    match crate::coordinator::session_manager::reset_stale_active_sessions(repo_root, 1800) {
        Ok(n) if n > 0 => {
            if let Some(log) = logger {
                let _ = log.note(format!(
                    "- Startup session recovery: reset {} stale active session(s) to available",
                    n
                ));
            }
        }
        Ok(_) => {}
        Err(e) => {
            if let Some(log) = logger {
                let _ = log.note(format!("- Warning: startup session recovery failed: {}", e));
            }
        }
    }

    let mut run_state = CoordinatorRunState::new();
    // ── Part D: restore persisted throttle state on startup ─────────────
    {
        let storage_paths = crate::coordinator_storage::CoordinatorStoragePaths::from_project_paths(
            &crate::ProjectPaths::from_root(repo_root),
        );
        let sqlite = crate::coordinator_storage::SqliteStorage::new(storage_paths);
        match sqlite.load_throttle_registry() {
            Ok(reg) if !reg.is_empty() => {
                if let Some(log) = logger {
                    let _ = log.note(format!(
                        "- Restored {} persisted tool throttle(s)",
                        reg.len()
                    ));
                }
                run_state.throttle_registry = reg;
            }
            Ok(_) => {} // empty — nothing to restore
            Err(e) => {
                if let Some(log) = logger {
                    let _ = log.note(format!(
                        "- Warning: failed to load persisted throttle state: {}",
                        e
                    ));
                }
            }
        }
    }

    // ── Part E: replay unread events from SQLite on startup ─────────────
    crate::coordinator::control_plane::consume_runtime_events(repo_root, &mut run_state, logger)?;
    crate::coordinator::control_plane::apply_runtime_event_bus_updates(
        repo_root,
        env_cfg,
        coordinator,
        &mut run_state,
        logger,
    )?;

    // ── Part F: §11.1 Steps 7-10 — startup recovery sweep ───────────────
    // Inspects worktree state (step 7), Git branch/merge state (step 8),
    // runs deterministic PRD reconciliation (step 9), and persists
    // recovery classifications to SQLite (step 10).
    // Must complete before any new dispatch (step 11).
    {
        let reference_branch = env_cfg.delivery_branch(coordinator);
        // We cannot cheaply coerce &dyn CoordinatorLog into &dyn Fn(String)
        // across lifetimes, so we collect the entries and log the summary
        // ourselves using the coordinator logger.
        match execute_startup_recovery_sweep(repo_root, reference_branch, false, None) {
            Ok(entries) => {
                let classified = entries.len();
                let mutated = entries.iter().filter(|e| e.mutated).count();
                if let Some(log) = logger {
                    for entry in &entries {
                        let _ = log.note(format!(
                            "- Recovery sweep task={} classification={} action=\"{}\"",
                            entry.task_id, entry.classification, entry.action
                        ));
                    }
                    if classified > 0 {
                        let _ = log.note(format!(
                            "- Startup recovery sweep: {} task(s) classified, {} state(s) corrected",
                            classified, mutated
                        ));
                    }
                }
            }
            Err(e) => {
                if let Some(log) = logger {
                    let _ = log.note(format!("- Warning: startup recovery sweep failed: {}", e));
                }
            }
        }
    }

    let mut backend = NativeControlPlaneBackend {
        scope,
        run_id: &run_id,
        epoch: next_epoch,
        repo_root,
        canonical,
        coordinator,
        env_cfg,
        logger,
        prd_file,
        run_state,
        phase_runner_max_attempts,
        coordinator_tool_override,
        phase_timeout_seconds,
        ghost_heartbeat_grace_seconds,
        last_logged_counts: None,
        last_cycle_progressed: false,
        loop_breaker: Default::default(),
        last_sqlite_heartbeat_at: None,
        cycle_started_at: None,
        last_cycle_seconds: 0,
    };

    let timeout_seconds = env_cfg.timeout_seconds.unwrap_or(cfg.timeout_seconds);
    let loop_cfg = ControlPlaneLoopConfig {
        timeout: if timeout_seconds > 0 {
            Some(Duration::from_secs(timeout_seconds as u64))
        } else {
            None
        },
        max_no_progress_cycles: 5,
    };

    // Set up graceful shutdown signal handling
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

    #[cfg(unix)]
    {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|e| MaccError::Io {
                path: "signal".into(),
                action: "setup sigterm handler".into(),
                source: e,
            })?;
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            .map_err(|e| MaccError::Io {
                path: "signal".into(),
                action: "setup sigint handler".into(),
                source: e,
            })?;

        tokio::spawn(async move {
            tokio::select! {
                _ = sigterm.recv() => {
                    let _ = shutdown_tx.send(true);
                }
                _ = sigint.recv() => {
                    let _ = shutdown_tx.send(true);
                }
            }
        });
    }

    if let Ok(ready_file) = std::env::var("MACC_COORDINATOR_READY_FILE") {
        std::fs::write(&ready_file, format!("{}\n", std::process::id())).map_err(|source| {
            MaccError::Io {
                path: ready_file,
                action: "publish coordinator readiness".into(),
                source,
            }
        })?;
    }
    let run_result = tokio::select! {
        res = run_control_plane(&mut backend, loop_cfg) => res,
        _ = shutdown_rx.changed() => {
            if let Some(log) = logger {
                let _ = log.note("- Graceful shutdown signal received".to_string());
            }
            Ok(())
        }
    };

    // Cancels an outstanding phase even on graceful signal or early failure.
    if let Some(mut job) = backend.run_state.phase_job.take() {
        job.cancel_and_wait().await;
    }
    let is_terminal_blocked = matches!(
        &run_result,
        Err(MaccError::Validation(message))
            if message.starts_with("Coordinator cannot continue:")
    );
    let operator_stop = match &run_result {
        Err(MaccError::Validation(message)) => match message.as_str() {
            "draining complete" => Some("Drain complete. Active work has finished."),
            "graceful stop complete" => Some("Graceful stop complete."),
            "force stopped by operator" => Some("Coordinator force-stopped by operator."),
            _ => None,
        },
        Ok(()) if *shutdown_rx.borrow() => Some("Coordinator stopped by operator signal."),
        _ => None,
    };
    let run_result = if operator_stop.is_some() {
        Ok(())
    } else {
        run_result
    };
    let pause_state = crate::coordinator::state_runtime::read_coordinator_pause_file(repo_root)
        .ok()
        .flatten();

    let result_label = if is_terminal_blocked {
        "blocked"
    } else if run_result.is_err() {
        "failed"
    } else if operator_stop.is_some() {
        "stopped_by_user"
    } else if pause_state.is_some() {
        "paused"
    } else {
        "success"
    };

    if let Some(log) = logger {
        // Queue delivery checks run after this function returns. Only the
        // queue can publish its final result; this is an intermediate status.
        let _ = if scope == PrdRunScope::Standalone {
            log.note(format!(
                "\n# Run footer\n- ended_at: {}\n- result: {}\n",
                crate::coordinator::helpers::now_iso_coordinator(),
                result_label
            ))
        } else {
            log.note(format!(
                "- PRD execution status: {result_label}; queue delivery validation follows"
            ))
        };
    }

    // Use this run's dispatch state: draining jobs can produce more than twenty
    // events after the budget marker, and prior runs' markers are irrelevant.
    let normal_stop_reason = if backend.run_state.dispatch_limit_event_emitted {
        "dispatch limit reached"
    } else {
        "all tasks completed"
    };

    if let Some(mut r) = sqlite.get_coordinator_run(&run_id)? {
        r.status = result_label.to_string();
        r.stopped_at = Some(chrono::Utc::now().to_rfc3339());
        if let Err(err) = &run_result {
            r.stop_reason = Some(err.to_string());
        } else if let Some(reason) = operator_stop {
            r.stop_reason = Some(reason.into());
        } else if let Some(pause) = pause_state.as_ref() {
            r.stop_reason = Some(pause.reason.clone());
        } else {
            // Normal completion (exit 0): persist the human-readable reason so
            // it is not lost the way it previously was.
            r.stop_reason = Some(normal_stop_reason.to_string());
        }
        sqlite.upsert_coordinator_run(&r)?;
    }

    if run_result.is_err() {
        if let Err(err) = &run_result {
            let _ = crate::coordinator::helpers::append_coordinator_event_with_severity(
                repo_root,
                EventKind::CommandEnd,
                "-",
                "run",
                result_label,
                &format!("Coordinator run {result_label}: {err}"),
                "blocking",
            );
        }
        terminate_active_jobs(&backend.run_state, true, Duration::ZERO)?;
        backend.run_state.active_jobs.clear();
        backend.run_state.join_set.abort_all();
        backend.run_state.active_merge_jobs.clear();
        backend.run_state.merge_join_set.abort_all();
        return run_result;
    }

    if let Some(reason) = operator_stop {
        crate::coordinator::helpers::append_coordinator_event_with_severity(
            repo_root,
            EventKind::CommandEnd,
            "-",
            "run",
            result_label,
            reason,
            "info",
        )?;
    } else {
        let _ = crate::coordinator::helpers::append_coordinator_run_complete_event(repo_root);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn publication_conflicts_wait_for_operator() {
        for reason in [
            "base_checked_out_dirty",
            "generated_task_files",
            "base_moved",
        ] {
            let detail = format!("failure:local_merge step=publish reason={reason} branch=task");
            assert_eq!(
                super::is_operator_blocked_merge(&detail),
                reason != "base_moved"
            );
        }
    }

    use super::*;
    use crate::coordinator::engine::retry::RetryStrategy;
    use crate::coordinator::error_normalizer::ErrorNormalizer;
    use crate::coordinator::rate_limit::{E601_RATE_LIMITED, E602_QUOTA_EXHAUSTED};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn run_git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git command");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[derive(Clone)]
    struct StubNormalizer {
        tool_error: ToolError,
    }

    impl ErrorNormalizer for StubNormalizer {
        fn normalize(&self, _exit_code: i32, _stderr: &str, _stdout: &str) -> Option<ToolError> {
            Some(self.tool_error.clone())
        }
    }

    fn make_classification_input(
        success: bool,
        completion_kind: Option<PerformerCompletionKind>,
    ) -> JobCompletionInput {
        JobCompletionInput {
            success,
            attempt: 1,
            max_attempts: 1,
            timed_out: false,
            phase_timeout_seconds: 300,
            elapsed_seconds: 5,
            status_text: "performer failed".to_string(),
            completion_kind,
            error_code: None,
            error_origin: None,
            error_message: None,
            result_explanation: None,
            unmet_preconditions: Vec::new(),
            auto_retry_error_codes: Vec::new(),
            auto_retry_max: 0,
            backoff_base_seconds: 30,
            backoff_max_seconds: 300,
            normalizer_input: None,
        }
    }

    fn make_repo_with_commit_ahead(base_branch: &str) -> PathBuf {
        let mut repo = std::env::temp_dir();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        repo.push(format!("macc-engine-ipc-{}", nanos));
        fs::create_dir_all(&repo).expect("create temp repo");

        run_git(&repo, &["init"]);
        run_git(&repo, &["checkout", "-b", base_branch]);
        fs::write(repo.join("fixture.txt"), "base\n").expect("write base fixture");
        run_git(&repo, &["add", "fixture.txt"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=MACC Test",
                "-c",
                "user.email=macc-test@example.com",
                "commit",
                "-m",
                "base commit",
            ],
        );

        run_git(&repo, &["checkout", "-b", "task/ipc-override"]);
        fs::write(repo.join("fixture.txt"), "base\nahead\n").expect("write ahead fixture");
        run_git(&repo, &["add", "fixture.txt"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=MACC Test",
                "-c",
                "user.email=macc-test@example.com",
                "commit",
                "-m",
                "ahead commit",
            ],
        );

        repo
    }

    fn make_salvage_repo(
        base_branch: &str,
        task_id: &str,
        conflict: bool,
    ) -> (PathBuf, String, PathBuf) {
        let mut repo = std::env::temp_dir();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        repo.push(format!("macc-engine-salvage-{}", nanos));
        fs::create_dir_all(&repo).expect("create temp repo");

        run_git(&repo, &["init"]);
        // Set local git identity so merge commits succeed on CI (no global identity configured).
        run_git(&repo, &["config", "user.name", "MACC Test"]);
        run_git(&repo, &["config", "user.email", "macc-test@example.com"]);
        run_git(&repo, &["checkout", "-b", base_branch]);
        fs::write(repo.join("fixture.txt"), "base\n").expect("write base fixture");
        run_git(&repo, &["add", "fixture.txt"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=MACC Test",
                "-c",
                "user.email=macc-test@example.com",
                "commit",
                "-m",
                "base commit",
            ],
        );

        let task_branch = format!("task/{}", task_id.to_ascii_lowercase());
        run_git(&repo, &["checkout", "-b", &task_branch]);
        fs::write(
            repo.join("task.txt"),
            format!("task {}\ncommitted work\n", task_id),
        )
        .expect("write task fixture");
        run_git(&repo, &["add", "task.txt"]);
        run_git(
            &repo,
            &[
                "-c",
                "user.name=MACC Test",
                "-c",
                "user.email=macc-test@example.com",
                "commit",
                "-m",
                &format!("macc: {} - salvage candidate", task_id),
            ],
        );
        if conflict {
            fs::write(repo.join("fixture.txt"), "task-side-change\n").expect("write task change");
            run_git(&repo, &["add", "fixture.txt"]);
            run_git(
                &repo,
                &[
                    "-c",
                    "user.name=MACC Test",
                    "-c",
                    "user.email=macc-test@example.com",
                    "commit",
                    "-m",
                    &format!("macc: {} - conflicting change", task_id),
                ],
            );
        }

        run_git(&repo, &["checkout", base_branch]);
        if conflict {
            fs::write(repo.join("fixture.txt"), "base-side-change\n").expect("write base change");
            run_git(&repo, &["add", "fixture.txt"]);
            run_git(
                &repo,
                &[
                    "-c",
                    "user.name=MACC Test",
                    "-c",
                    "user.email=macc-test@example.com",
                    "commit",
                    "-m",
                    "base conflicting change",
                ],
            );
        }

        let mut worktree = std::env::temp_dir();
        let wt_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        worktree.push(format!("macc-engine-salvage-wt-{}", wt_nanos));
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                worktree.to_string_lossy().as_ref(),
                &task_branch,
            ],
        );

        (repo, task_branch, worktree)
    }

    #[test]
    fn plan_advance_testing_phase() {
        let phases_enabled = crate::config::PhasesConfig {
            testing: crate::config::PhaseConfig {
                enabled: true,
                ..Default::default()
            },
            review: crate::config::PhaseConfig {
                enabled: true,
                ..Default::default()
            },
        };
        let phases_disabled = crate::config::PhasesConfig {
            testing: crate::config::PhaseConfig {
                enabled: false,
                ..Default::default()
            },
            review: crate::config::PhaseConfig {
                enabled: true,
                ..Default::default()
            },
        };

        // When testing is enabled:
        // InProgress should transition to RunPhase("test") / WorkflowState::Testing
        assert!(matches!(
            plan_advance(WorkflowState::InProgress, None, 0, &phases_enabled),
            AdvancePlan::RunPhase(PhaseTransition {
                mode: "test",
                next_state: WorkflowState::Testing,
                ..
            })
        ));

        // Testing should transition to RunPhase("review") / WorkflowState::Reviewing if review enabled
        assert!(matches!(
            plan_advance(WorkflowState::Testing, None, 0, &phases_enabled),
            AdvancePlan::RunPhase(PhaseTransition {
                mode: "review",
                next_state: WorkflowState::Reviewing,
                ..
            })
        ));

        // Corrections re-enter validation, including enabled tests.
        assert!(matches!(
            plan_advance(WorkflowState::ChangesRequested, None, 0, &phases_enabled),
            AdvancePlan::RunPhase(PhaseTransition {
                mode: "fix",
                next_state: WorkflowState::InProgress,
                ..
            })
        ));

        // When testing is disabled:
        // InProgress should transition to RunPhase("review") / WorkflowState::Reviewing if review enabled
        assert!(matches!(
            plan_advance(WorkflowState::InProgress, None, 0, &phases_disabled),
            AdvancePlan::RunPhase(PhaseTransition {
                mode: "review",
                next_state: WorkflowState::Reviewing,
                ..
            })
        ));

        // Corrections re-enter validation; review remains subject to its cycle budget.
        assert!(matches!(
            plan_advance(WorkflowState::ChangesRequested, None, 0, &phases_disabled),
            AdvancePlan::RunPhase(PhaseTransition {
                mode: "fix",
                next_state: WorkflowState::InProgress,
                ..
            })
        ));
    }

    #[test]
    fn plan_advance_maps_states() {
        let phases = crate::config::PhasesConfig {
            testing: crate::config::PhaseConfig {
                enabled: false,
                ..Default::default()
            },
            review: crate::config::PhaseConfig {
                enabled: true,
                ..Default::default()
            },
        };
        // Default (unlimited review cycles)
        assert!(matches!(
            plan_advance(WorkflowState::InProgress, None, 0, &phases),
            AdvancePlan::RunPhase(PhaseTransition { mode: "review", .. })
        ));
        assert!(matches!(
            plan_advance(WorkflowState::PrOpen, None, 0, &phases),
            AdvancePlan::Merge
        ));
        assert!(matches!(
            plan_advance(WorkflowState::ChangesRequested, None, 0, &phases),
            AdvancePlan::RunPhase(PhaseTransition { mode: "fix", .. })
        ));
        assert!(matches!(
            plan_advance(WorkflowState::Queued, None, 0, &phases),
            AdvancePlan::Merge
        ));
        assert!(matches!(
            plan_advance(WorkflowState::Todo, None, 0, &phases),
            AdvancePlan::Noop
        ));
    }

    #[test]
    fn plan_advance_max_review_cycles_zero_skips_review() {
        let phases = crate::config::PhasesConfig {
            testing: crate::config::PhaseConfig {
                enabled: false,
                ..Default::default()
            },
            review: crate::config::PhaseConfig {
                enabled: true,
                ..Default::default()
            },
        };
        // max_review_cycles=0 → skip review entirely
        assert!(matches!(
            plan_advance(WorkflowState::InProgress, Some(0), 0, &phases),
            AdvancePlan::Merge
        ));
        // An existing rejected review cannot be bypassed by disabling future reviews.
        assert!(matches!(
            plan_advance(WorkflowState::ChangesRequested, Some(0), 0, &phases),
            AdvancePlan::ReviewBudgetExhausted
        ));
    }

    #[test]
    fn plan_advance_max_review_cycles_one_allows_single_fix() {
        let phases = crate::config::PhasesConfig {
            testing: crate::config::PhaseConfig {
                enabled: false,
                ..Default::default()
            },
            review: crate::config::PhaseConfig {
                enabled: true,
                ..Default::default()
            },
        };
        // max=1, 0 cycles done → allow fix
        assert!(matches!(
            plan_advance(WorkflowState::ChangesRequested, Some(1), 0, &phases),
            AdvancePlan::RunPhase(PhaseTransition { mode: "fix", .. })
        ));
        // The first completed review still owns its requested correction.
        assert!(matches!(
            plan_advance(WorkflowState::ChangesRequested, Some(1), 1, &phases),
            AdvancePlan::RunPhase(PhaseTransition { mode: "fix", .. })
        ));
    }

    #[test]
    fn plan_advance_max_review_cycles_n_caps_loops() {
        let phases = crate::config::PhasesConfig {
            testing: crate::config::PhaseConfig {
                enabled: false,
                ..Default::default()
            },
            review: crate::config::PhaseConfig {
                enabled: true,
                ..Default::default()
            },
        };
        // max=3, 2 done → allow another
        assert!(matches!(
            plan_advance(WorkflowState::ChangesRequested, Some(3), 2, &phases),
            AdvancePlan::RunPhase(PhaseTransition { mode: "fix", .. })
        ));
        // The third completed review still owns its correction.
        assert!(matches!(
            plan_advance(WorkflowState::ChangesRequested, Some(3), 3, &phases),
            AdvancePlan::RunPhase(PhaseTransition { mode: "fix", .. })
        ));
        // Older/inconsistent counters above the budget must block, never merge.
        assert!(matches!(
            plan_advance(WorkflowState::ChangesRequested, Some(3), 5, &phases),
            AdvancePlan::ReviewBudgetExhausted
        ));
    }

    #[test]
    fn apply_phase_failure_sets_blocked_failed() {
        let mut task = json!({ "id": "T1", "state": "in_progress" });
        apply_phase_failure(&mut task, "review", "boom", "2026-02-20T00:00:00Z").unwrap();
        assert_eq!(task["state"], "blocked");
        assert_eq!(task["task_runtime"]["status"], "failed");
        assert_eq!(task["task_runtime"]["current_phase"], "review");
    }

    #[test]
    fn apply_dispatch_claim_sets_runtime_and_worktree() {
        let mut task = json!({ "id": "T2", "state": "todo" });
        let update = DispatchClaimUpdate {
            task_id: "T2".to_string(),
            tool: "codex".to_string(),
            worktree_path: "/tmp/wt".to_string(),
            branch: "ai/codex/x".to_string(),
            base_branch: "main".to_string(),
            last_commit: "abc".to_string(),
            session_id: "s-1".to_string(),
            active_session_id: Some("tool-session-1".to_string()),
            pid: None,
            phase: "dev".to_string(),
            now: "2026-02-20T00:00:00Z".to_string(),
            run_id: "run-1".to_string(),
            coordinator_epoch: 1,
        };
        apply_dispatch_claim(&mut task, &update);
        assert_eq!(task["state"], "claimed");
        assert_eq!(task["task_runtime"]["status"], "dispatched");
        assert_eq!(task["task_runtime"]["active_session_id"], "tool-session-1");
        assert_eq!(task["task_runtime"]["pid"], serde_json::Value::Null);

        apply_dispatch_pid(&mut task, Some(123));
        assert_eq!(task["task_runtime"]["status"], "running");
        assert_eq!(task["task_runtime"]["pid"], 123);
    }

    #[test]
    fn apply_job_completion_success_sets_in_progress() {
        let mut task =
            json!({"id":"T3","state":"claimed","task_runtime":{"status":"running","pid":123}});
        let out = apply_job_completion(
            &mut task,
            &JobCompletionInput {
                success: true,
                attempt: 1,
                max_attempts: 1,
                timed_out: false,
                phase_timeout_seconds: 0,
                elapsed_seconds: 2,
                status_text: "exit status: 0".to_string(),
                completion_kind: None,
                error_code: None,
                error_origin: None,
                error_message: None,
                result_explanation: None,
                unmet_preconditions: Vec::new(),
                auto_retry_error_codes: Vec::new(),
                auto_retry_max: 0,
                backoff_base_seconds: 30,
                backoff_max_seconds: 300,
                normalizer_input: None,
            },
            &NormalizerRegistry::empty(),
            "2026-02-21T00:00:00Z",
        );
        assert!(!out.should_retry);
        assert_eq!(task["state"], "in_progress");
        assert_eq!(task["task_runtime"]["status"], "phase_done");
        assert!(task["task_runtime"]["pid"].is_null());
    }

    #[test]
    fn apply_job_completion_already_satisfied_is_explicit_success() {
        let mut task =
            json!({"id":"T3b","state":"claimed","task_runtime":{"status":"running","pid":123}});
        let out = apply_job_completion(
            &mut task,
            &JobCompletionInput {
                success: true,
                attempt: 1,
                max_attempts: 1,
                timed_out: false,
                phase_timeout_seconds: 0,
                elapsed_seconds: 1,
                status_text: "task already satisfied; verified axum/tokio config".to_string(),
                completion_kind: Some(PerformerCompletionKind::AlreadySatisfied),
                error_code: None,
                error_origin: None,
                error_message: None,
                result_explanation: None,
                unmet_preconditions: Vec::new(),
                auto_retry_error_codes: Vec::new(),
                auto_retry_max: 0,
                backoff_base_seconds: 30,
                backoff_max_seconds: 300,
                normalizer_input: None,
            },
            &NormalizerRegistry::empty(),
            "2026-02-21T00:00:00Z",
        );
        assert!(!out.should_retry);
        assert_eq!(out.status_label, "already_satisfied");
        assert_eq!(
            out.completion_kind,
            Some(PerformerCompletionKind::AlreadySatisfied)
        );
        assert_eq!(task["state"], "merged");
        assert_eq!(task["task_runtime"]["status"], "idle");
        assert_eq!(task["task_runtime"]["completion_kind"], "already_satisfied");
        assert!(task["task_runtime"]["current_phase"].is_null());
    }

    #[test]
    fn apply_job_completion_success_without_changes_bypasses_review() {
        let mut task =
            json!({"id":"T3c","state":"claimed","task_runtime":{"status":"running","pid":123}});
        let out = apply_job_completion(
            &mut task,
            &JobCompletionInput {
                success: true,
                attempt: 1,
                max_attempts: 1,
                timed_out: false,
                phase_timeout_seconds: 0,
                elapsed_seconds: 1,
                status_text: "performer finished but no changes made".to_string(),
                completion_kind: Some(PerformerCompletionKind::SuccessWithoutChanges),
                error_code: None,
                error_origin: None,
                error_message: None,
                result_explanation: None,
                unmet_preconditions: Vec::new(),
                auto_retry_error_codes: Vec::new(),
                auto_retry_max: 0,
                backoff_base_seconds: 30,
                backoff_max_seconds: 300,
                normalizer_input: None,
            },
            &NormalizerRegistry::empty(),
            "2026-02-21T00:00:00Z",
        );
        assert!(!out.should_retry);
        assert_eq!(out.status_label, "success_without_changes");
        assert_eq!(task["state"], "merged");
        assert_eq!(task["task_runtime"]["status"], "idle");
        assert_eq!(
            task["task_runtime"]["completion_kind"],
            "success_without_changes"
        );
        assert!(task["task_runtime"]["current_phase"].is_null());
    }

    #[test]
    fn apply_job_completion_ipc_phase_done_with_commits_ahead_overrides_failed_exit() {
        let repo = make_repo_with_commit_ahead("main");
        let mut task = json!({
            "id":"T3d",
            "state":"claimed",
            "base_branch":"main",
            "worktree":{"worktree_path": repo.to_string_lossy().to_string()},
            "task_runtime":{"status":"running","pid":123}
        });
        let out = apply_job_completion(
            &mut task,
            &JobCompletionInput {
                success: false,
                attempt: 1,
                max_attempts: 1,
                timed_out: false,
                phase_timeout_seconds: 0,
                elapsed_seconds: 1,
                status_text: "exit status: 1".to_string(),
                completion_kind: Some(PerformerCompletionKind::SuccessWithChanges),
                error_code: Some("E101".to_string()),
                error_origin: Some("runner".to_string()),
                error_message: Some("non-zero exit".to_string()),
                result_explanation: None,
                unmet_preconditions: Vec::new(),
                auto_retry_error_codes: Vec::new(),
                auto_retry_max: 0,
                backoff_base_seconds: 30,
                backoff_max_seconds: 300,
                normalizer_input: None,
            },
            &NormalizerRegistry::empty(),
            "2026-02-21T00:00:00Z",
        );

        assert!(!out.should_retry);
        assert_eq!(out.status_label, "phase_done");
        assert_eq!(
            out.completion_kind,
            Some(PerformerCompletionKind::SuccessWithChanges)
        );
        assert_eq!(task["state"], "in_progress");
        assert_eq!(task["task_runtime"]["status"], "phase_done");

        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn apply_job_completion_no_ipc_signal_keeps_failed_exit_classification() {
        let mut task = json!({
            "id":"T3e",
            "state":"claimed",
            "task_runtime":{"status":"running","pid":123}
        });
        let out = apply_job_completion(
            &mut task,
            &JobCompletionInput {
                success: false,
                attempt: 1,
                max_attempts: 1,
                timed_out: false,
                phase_timeout_seconds: 300,
                elapsed_seconds: 5,
                status_text: "performer failed".to_string(),
                completion_kind: None,
                error_code: Some("E201".to_string()),
                error_origin: Some("runner".to_string()),
                error_message: Some("auth error".to_string()),
                result_explanation: None,
                unmet_preconditions: Vec::new(),
                auto_retry_error_codes: Vec::new(),
                auto_retry_max: 0,
                backoff_base_seconds: 30,
                backoff_max_seconds: 300,
                normalizer_input: None,
            },
            &NormalizerRegistry::empty(),
            "2026-02-21T00:00:00Z",
        );

        assert_eq!(out.status_label, "failed");
        assert_eq!(task["task_runtime"]["last_error_code"], "E201");
    }

    #[test]
    fn output_protocol_failure_keeps_assignment_and_phase_instead_of_e906_or_blind_retry() {
        let mut task = json!({"id":"protocol", "state":"claimed", "tool":"fake",
            "worktree":{"worktree_path":"/unavailable/retained-worker", "branch":"ai/fake/worker-01"},
            "task_runtime":{"status":"running","pid":123,"current_phase":"fix"}});
        let mut input =
            make_classification_input(false, Some(PerformerCompletionKind::ErrorWithoutChanges));
        input.error_code = Some("E103".into());
        input.error_origin = Some("output_protocol".into());
        input.error_message =
            Some("Missing explicit MACC_TASK_RESULT; raw transcript retained".into());
        input.result_explanation = Some("no explanation provided".into());
        let result = apply_job_completion(
            &mut task,
            &input,
            &NormalizerRegistry::empty(),
            "2026-11-14T14:36:16Z",
        );
        assert!(!result.should_retry);
        assert_eq!(result.status_label, "failed");
        assert_eq!(task["state"], "blocked");
        assert_eq!(task["task_runtime"]["last_error_code"], "E103");
        assert_eq!(
            task["task_runtime"]["last_error_message"],
            input.error_message.unwrap()
        );
        assert_eq!(task["task_runtime"]["current_phase"], "fix");
        assert_eq!(task["tool"], "fake");
        assert_eq!(task["worktree"]["branch"], "ai/fake/worker-01");
        assert!(task["task_runtime"]["completion_kind"].is_null());
        assert!(task["task_runtime"]["pid"].is_null());
    }

    #[test]
    fn lost_session_lease_keeps_worker_and_does_not_retry_provider_success() {
        let mut task = json!({"id":"lease","state":"claimed","tool":"fixture",
            "worktree":{"worktree_path":"/unavailable/worker","branch":"ai/worker"},
            "task_runtime":{"status":"running","pid":123,"current_phase":"fix"}});
        let mut input =
            make_classification_input(false, Some(PerformerCompletionKind::SuccessWithChanges));
        input.error_code = Some("E901".into());
        input.error_origin = Some("runner".into());
        input.error_message = Some("Session lease heartbeat failed".into());
        let result = apply_job_completion(
            &mut task,
            &input,
            &NormalizerRegistry::empty(),
            "2026-11-21T12:00:00Z",
        );
        assert!(!result.should_retry);
        assert_eq!(task["state"], "blocked");
        assert_eq!(task["task_runtime"]["last_error_code"], "E901");
        assert_eq!(
            task["task_runtime"]["last_error_message"],
            input.error_message.unwrap()
        );
        assert_eq!(task["task_runtime"]["current_phase"], "fix");
        assert_eq!(task["worktree"]["branch"], "ai/worker");
        assert!(task["task_runtime"]["completion_kind"].is_null());
    }

    #[test]
    fn classify_completion_error_ipc_with_commits_uses_ipc_authority() {
        let input =
            make_classification_input(false, Some(PerformerCompletionKind::SuccessWithChanges));
        let classified = classify_completion_error(&input, None, true);

        assert_eq!(
            classified.completion_authority,
            CompletionAuthority::IpcSignal
        );
        assert!(classified.completion_success);
        assert_eq!(
            classified.completion_kind,
            Some(PerformerCompletionKind::SuccessWithChanges)
        );
    }

    #[test]
    fn classify_completion_error_failed_exit_preserves_native_kind_without_claiming_success() {
        let input =
            make_classification_input(false, Some(PerformerCompletionKind::SuccessWithChanges));
        let classified = classify_completion_error(&input, None, false);

        assert_eq!(
            classified.completion_authority,
            CompletionAuthority::IpcSignal
        );
        assert!(!classified.completion_success);
        assert_eq!(
            classified.completion_kind,
            Some(PerformerCompletionKind::SuccessWithChanges)
        );
    }

    #[test]
    fn classify_completion_error_sets_rate_limit_class_from_normalizer() {
        let mut input = make_classification_input(false, None);
        input.normalizer_input = Some(NormalizerInput {
            exit_code: 1,
            stderr: "429 rate limit".to_string(),
            stdout: String::new(),
        });
        let normalizer = StubNormalizer {
            tool_error: ToolError {
                provider: "stub".to_string(),
                canonical_class: CanonicalClass::RateLimit,
                retryable: true,
                retry_after_seconds: Some(30),
                user_action_required: false,
                raw_message: "rate-limited".to_string(),
                error_code: E601_RATE_LIMITED.to_string(),
                request_id: None,
                attempt: 0,
                operation: String::new(),
            },
        };
        let classified = classify_completion_error(&input, Some(&normalizer), false);

        assert_eq!(classified.canonical_class, CanonicalClass::RateLimit);
        assert_eq!(classified.error_code, E601_RATE_LIMITED);
        assert_eq!(
            classified
                .tool_error
                .as_ref()
                .map(|te| te.error_code.as_str()),
            Some(E601_RATE_LIMITED)
        );
    }

    #[test]
    fn classify_completion_error_sets_quota_class_from_normalizer() {
        let mut input = make_classification_input(false, None);
        input.normalizer_input = Some(NormalizerInput {
            exit_code: 1,
            stderr: "ERROR: quota exhausted".to_string(),
            stdout: String::new(),
        });
        let normalizer = StubNormalizer {
            tool_error: ToolError {
                provider: "stub".to_string(),
                canonical_class: CanonicalClass::QuotaExhausted,
                retryable: false,
                retry_after_seconds: Some(3600),
                user_action_required: true,
                raw_message: "quota exhausted".to_string(),
                error_code: E602_QUOTA_EXHAUSTED.to_string(),
                request_id: None,
                attempt: 0,
                operation: String::new(),
            },
        };
        let classified = classify_completion_error(&input, Some(&normalizer), false);

        assert_eq!(classified.canonical_class, CanonicalClass::QuotaExhausted);
        assert_eq!(classified.error_code, E602_QUOTA_EXHAUSTED);
        assert_eq!(
            classified
                .tool_error
                .as_ref()
                .map(|te| te.error_code.as_str()),
            Some(E602_QUOTA_EXHAUSTED)
        );
    }

    fn make_strategy_task() -> Task {
        parse_compat_task(&json!({
            "id":"S1",
            "state":"claimed",
            "assignee":"agentA",
            "tool":"claude",
            "worktree":{"worktree_path":"/tmp/wt-s1","branch":"task/S1","base_branch":"main"},
            "task_runtime":{"status":"running","pid":123,"retries":1}
        }))
    }

    #[test]
    fn resolve_retry_strategy_maps_core_variants() {
        let task = make_strategy_task();
        let cfg = CoordinatorConfigResolved {
            auto_retry_error_codes: vec!["E201".to_string()],
            auto_retry_max: 2,
            backoff_base_seconds: 30,
            backoff_max_seconds: 300,
        };

        let mut phase_done_input = make_classification_input(true, None);
        phase_done_input.status_text = "ok".to_string();
        let phase_done_classified = classify_completion_error(&phase_done_input, None, false);
        let phase_done = resolve_retry_strategy(
            &task,
            &phase_done_input,
            &phase_done_classified,
            &cfg,
            true,
            "2026-02-21T00:00:00Z",
        );
        assert!(matches!(phase_done, RetryStrategy::PhaseDone { .. }));

        let merge_input =
            make_classification_input(true, Some(PerformerCompletionKind::AlreadySatisfied));
        let merge_classified = classify_completion_error(&merge_input, None, false);
        let merge = resolve_retry_strategy(
            &task,
            &merge_input,
            &merge_classified,
            &cfg,
            true,
            "2026-02-21T00:00:00Z",
        );
        assert!(matches!(merge, RetryStrategy::Merge { .. }));

        let mut retry_input = make_classification_input(false, None);
        retry_input.attempt = 1;
        retry_input.max_attempts = 2;
        let retry_classified = classify_completion_error(&retry_input, None, false);
        let retry = resolve_retry_strategy(
            &task,
            &retry_input,
            &retry_classified,
            &cfg,
            true,
            "2026-02-21T00:00:00Z",
        );
        assert!(matches!(
            retry,
            RetryStrategy::Retry {
                outcome: RetryOutcome::AttemptRetry { .. },
                ..
            }
        ));

        let mut block_input = make_classification_input(false, None);
        block_input.attempt = 1;
        block_input.max_attempts = 1;
        block_input.error_code = Some("E999".to_string());
        let block_classified = classify_completion_error(&block_input, None, false);
        let block = resolve_retry_strategy(
            &task,
            &block_input,
            &block_classified,
            &cfg,
            true,
            "2026-02-21T00:00:00Z",
        );
        assert!(matches!(
            block,
            RetryStrategy::Block {
                outcome: BlockOutcome::TerminalFailure { .. },
                ..
            }
        ));
    }

    #[test]
    fn apply_state_transitions_updates_state_fields_consistently() {
        let now = "2026-02-21T00:00:00Z";
        let mut retry_task = make_strategy_task();
        let retry_out = apply_state_transitions(
            &mut retry_task,
            &RetryStrategy::Retry {
                same_worktree: false,
                reason: "tool error".to_string(),
                outcome: RetryOutcome::ToolReportedError {
                    completion_kind: PerformerCompletionKind::ErrorWithoutChanges,
                    tool_error: None,
                },
            },
            now,
        );
        assert_eq!(retry_out.status_label, "error_without_changes");
        assert_eq!(retry_task.state, "todo");
        assert!(retry_task.worktree.is_none());
        assert!(retry_task.assignee.is_none());

        let mut auto_retry_task = make_strategy_task();
        let auto_retry_out = apply_state_transitions(
            &mut auto_retry_task,
            &RetryStrategy::Retry {
                same_worktree: false,
                reason: "auto-retry scheduled for error code E201".to_string(),
                outcome: RetryOutcome::AutoRetry {
                    error: CompletionErrorDetails {
                        code: "E201".to_string(),
                        origin: "runner".to_string(),
                        message: "auth".to_string(),
                    },
                    tool_error: None,
                    now_ts: 0,
                },
            },
            now,
        );
        assert_eq!(auto_retry_out.status_label, "auto_retry");
        assert_eq!(auto_retry_task.state, "todo");
        assert_eq!(auto_retry_task.task_runtime.retries_count(), 2);

        let mut block_task = make_strategy_task();
        let block_out = apply_state_transitions(
            &mut block_task,
            &RetryStrategy::Block {
                reason: "terminal failure".to_string(),
                outcome: BlockOutcome::InvalidInput,
            },
            now,
        );
        assert_eq!(block_out.status_label, "failed");
        assert_eq!(block_task.state, "blocked");

        let mut merge_task = make_strategy_task();
        let merge_out = apply_state_transitions(
            &mut merge_task,
            &RetryStrategy::Merge {
                detail: "already satisfied".to_string(),
                completion_kind: PerformerCompletionKind::AlreadySatisfied,
                tool_error: None,
            },
            now,
        );
        assert_eq!(merge_out.status_label, "already_satisfied");
        assert_eq!(merge_task.state, "merged");
        assert!(merge_task.worktree.is_some());

        let mut phase_done_task = make_strategy_task();
        let phase_done_out = apply_state_transitions(
            &mut phase_done_task,
            &RetryStrategy::PhaseDone {
                detail: "phase done".to_string(),
                completion_kind: PerformerCompletionKind::SuccessWithChanges,
            },
            now,
        );
        assert_eq!(phase_done_out.status_label, "phase_done");
        assert_eq!(phase_done_task.state, "in_progress");

        let mut noop_task = make_strategy_task();
        let noop_out = apply_state_transitions(&mut noop_task, &RetryStrategy::NoOp, now);
        assert_eq!(noop_out.status_label, "failed");
        assert_eq!(noop_task.state, "claimed");
    }

    #[test]
    fn already_satisfied_task_does_not_schedule_review_or_merge() {
        let mut registry = json!({
            "tasks": [
                {
                    "id": "DONE",
                    "title": "done",
                    "state": "claimed",
                    "priority": "0",
                    "dependencies": [],
                    "exclusive_resources": [],
                    "task_runtime": {
                        "status": "running",
                        "pid": 123
                    }
                },
                {
                    "id": "NEXT",
                    "title": "next",
                    "state": "todo",
                    "priority": "1",
                    "dependencies": [],
                    "exclusive_resources": []
                }
            ],
            "resource_locks": {}
        });
        let completion = apply_job_completion_in_registry(
            &mut registry,
            "DONE",
            &JobCompletionInput {
                success: true,
                attempt: 1,
                max_attempts: 1,
                timed_out: false,
                phase_timeout_seconds: 0,
                elapsed_seconds: 1,
                status_text: "task already satisfied".to_string(),
                completion_kind: Some(PerformerCompletionKind::AlreadySatisfied),
                error_code: None,
                error_origin: None,
                error_message: None,
                result_explanation: None,
                unmet_preconditions: Vec::new(),
                auto_retry_error_codes: Vec::new(),
                auto_retry_max: 0,
                backoff_base_seconds: 30,
                backoff_max_seconds: 300,
                normalizer_input: None,
            },
            &NormalizerRegistry::empty(),
            "2026-02-21T00:00:00Z",
        )
        .expect("apply completion");
        assert_eq!(completion.status_label, "already_satisfied");
        assert_eq!(registry["tasks"][0]["state"], "merged");
        let actions = build_advance_actions(
            &registry,
            &HashSet::new(),
            "",
            None,
            &crate::config::PhasesConfig::default(),
            false,
        )
        .expect("advance actions");
        assert!(!actions.iter().any(|action| {
            matches!(
                action,
                AdvanceTaskAction::RunPhase { task_id, .. }
                    | AdvanceTaskAction::QueueMerge { task_id, .. }
                    if task_id == "DONE"
            )
        }));
    }

    #[test]
    fn success_without_changes_task_does_not_schedule_review_or_merge() {
        let mut registry = json!({
            "tasks": [
                {
                    "id": "DONE",
                    "title": "done",
                    "state": "claimed",
                    "priority": "0",
                    "dependencies": [],
                    "exclusive_resources": [],
                    "task_runtime": {
                        "status": "running",
                        "pid": 123
                    }
                },
                {
                    "id": "NEXT",
                    "title": "next",
                    "state": "todo",
                    "priority": "1",
                    "dependencies": [],
                    "exclusive_resources": []
                }
            ],
            "resource_locks": {}
        });
        let completion = apply_job_completion_in_registry(
            &mut registry,
            "DONE",
            &JobCompletionInput {
                success: true,
                attempt: 1,
                max_attempts: 1,
                timed_out: false,
                phase_timeout_seconds: 0,
                elapsed_seconds: 1,
                status_text: "task completed without code changes".to_string(),
                completion_kind: Some(PerformerCompletionKind::SuccessWithoutChanges),
                error_code: None,
                error_origin: None,
                error_message: None,
                result_explanation: None,
                unmet_preconditions: Vec::new(),
                auto_retry_error_codes: Vec::new(),
                auto_retry_max: 0,
                backoff_base_seconds: 30,
                backoff_max_seconds: 300,
                normalizer_input: None,
            },
            &NormalizerRegistry::empty(),
            "2026-02-21T00:00:00Z",
        )
        .expect("apply completion");
        assert_eq!(completion.status_label, "success_without_changes");
        assert_eq!(registry["tasks"][0]["state"], "merged");
        let actions = build_advance_actions(
            &registry,
            &HashSet::new(),
            "",
            None,
            &crate::config::PhasesConfig::default(),
            false,
        )
        .expect("advance actions");
        assert!(!actions.iter().any(|action| {
            matches!(
                action,
                AdvanceTaskAction::RunPhase { task_id, .. }
                    | AdvanceTaskAction::QueueMerge { task_id, .. }
                    if task_id == "DONE"
            )
        }));
    }

    // ── Ghost cleanup must not reclaim a task that already finished ────────
    //
    // A performer that completes and exits is indistinguishable from one that
    // crashed: the PID is gone and the heartbeats stop either way. When the
    // control-plane loop falls behind (which it does whenever several
    // performers saturate the machine), the completion sits queued while the
    // heartbeat ages past the grace window -- and reclaiming the task clears its
    // worktree, stranding the commits it just made. The durable event log is
    // the tiebreaker, and it is written the moment the result arrives.

    fn running_task_registry(claim_id: &str) -> serde_json::Value {
        json!({
            "tasks": [{
                "id":"T-GHOST",
                "state":"claimed",
                "assignee":"agentA",
                "worktree":{
                    "worktree_path":"/repo/.macc/worktree/worker-01",
                    "branch":"ai/codex/worker-01"
                },
                "task_runtime":{
                    "status":"running",
                    "current_phase":"dev",
                    "pid":999,
                    "claim_id":claim_id,
                    "last_heartbeat":"2026-02-21T00:00:00Z"
                }
            }]
        })
    }

    #[test]
    fn a_finished_task_is_not_reclaimed_even_when_its_process_is_gone() {
        let mut registry = running_task_registry("claim-1");
        let cleaned = cleanup_dead_runtime_tasks_in_registry_with(
            &mut registry,
            "2026-02-21T00:10:00Z", // 10 minutes later: well past any grace
            60,
            |_| false,                                             // process gone
            |task, claim| task == "T-GHOST" && claim == "claim-1", // result on record
            |_| None,
        )
        .unwrap();

        assert!(
            cleaned.is_empty(),
            "a task whose result is already recorded must not be reclaimed"
        );
        assert_eq!(registry["tasks"][0]["state"], "claimed");
        assert_eq!(
            registry["tasks"][0]["worktree"]["branch"], "ai/codex/worker-01",
            "the worktree pointer must survive -- it is the only route to the commits"
        );
    }

    #[test]
    fn a_crashed_task_with_no_recorded_result_is_still_reclaimed() {
        // The guard must not blanket-disable ghost cleanup: a genuinely dead
        // performer that never reported anything still has to be reclaimed.
        let mut registry = running_task_registry("claim-1");
        let cleaned = cleanup_dead_runtime_tasks_in_registry_with(
            &mut registry,
            "2026-02-21T00:10:00Z",
            60,
            |_| false,
            |_, _| false, // nothing on record
            |_| None,
        )
        .unwrap();

        assert_eq!(cleaned.len(), 1);
        assert_eq!(registry["tasks"][0]["state"], "todo");
        assert!(registry["tasks"][0]["worktree"].is_null());
    }

    #[test]
    fn a_result_from_a_different_claim_does_not_protect_the_current_one() {
        // Scoping matters: a result from an earlier attempt must not vouch for
        // the attempt running now, or a retry could never be reclaimed.
        let mut registry = running_task_registry("claim-2");
        let cleaned = cleanup_dead_runtime_tasks_in_registry_with(
            &mut registry,
            "2026-02-21T00:10:00Z",
            60,
            |_| false,
            |_, claim| claim == "claim-1", // stale claim only
            |_| None,
        )
        .unwrap();

        assert_eq!(cleaned.len(), 1, "a stale claim's result must not protect");
        assert_eq!(registry["tasks"][0]["state"], "todo");
    }

    #[test]
    fn a_live_process_is_never_consulted_against_the_event_log() {
        // The cheap PID check still short-circuits, so the common path does no
        // database work.
        let mut registry = running_task_registry("claim-1");
        let mut consulted = false;
        let cleaned = cleanup_dead_runtime_tasks_in_registry_with(
            &mut registry,
            "2026-02-21T00:10:00Z",
            60,
            |_| true, // process alive
            |_, _| {
                consulted = true;
                false
            },
            |_| None,
        )
        .unwrap();
        assert!(cleaned.is_empty());
        assert!(!consulted, "a live process needs no event-log lookup");
    }

    // ── Grace must account for the loop's own stalls ───────────────────────
    //
    // From a real run: the coordinator's normal cycle was 32s, but with three
    // performers saturating the machine it repeatedly took 120-259s while
    // `ghost_heartbeat_grace_seconds` was 90. Any performer that finished
    // during one of those stalls looked dead by the time the loop got round to
    // checking, and was reclaimed -- along with the worktree holding its
    // commits.

    #[test]
    fn a_stalled_cycle_widens_the_grace_window() {
        // The exact numbers from the run that lost three tasks.
        assert_eq!(super::ghost_grace_with_stall(90, 259), 349);
        assert_eq!(
            super::ghost_grace_with_stall(90, 120),
            210,
            "a 120s stall must not let a 90s-stale heartbeat count as death"
        );
    }

    #[test]
    fn a_prompt_cycle_leaves_the_grace_alone() {
        // 32s was this coordinator's healthy cadence; detection stays tight.
        assert_eq!(super::ghost_grace_with_stall(90, 0), 90);
        assert_eq!(super::ghost_grace_with_stall(90, 32), 122);
    }

    #[test]
    fn a_disabled_grace_is_never_widened() {
        // <= 0 means the operator turned the heartbeat test off; the PID check
        // stands alone and widening would silently re-enable a window.
        assert_eq!(super::ghost_grace_with_stall(0, 300), 0);
        assert_eq!(super::ghost_grace_with_stall(-1, 300), -1);
    }

    #[test]
    fn grace_widening_tolerates_nonsense_inputs() {
        // A clock that went backwards must not shrink the window, and a huge
        // stall must not overflow it into a negative one.
        assert_eq!(super::ghost_grace_with_stall(90, -500), 90);
        assert_eq!(super::ghost_grace_with_stall(i64::MAX, 10), i64::MAX);
    }

    /// The widened grace is what actually protects the task: with it, a
    /// heartbeat that is stale only because the loop stalled no longer trips
    /// ghost detection.
    #[test]
    fn a_heartbeat_stale_only_because_of_a_stall_is_not_a_ghost() {
        let mut registry = running_task_registry("claim-1");
        // Heartbeat is 150s old; configured grace 90s; previous cycle took 200s.
        let cleaned = cleanup_dead_runtime_tasks_in_registry_with(
            &mut registry,
            "2026-02-21T00:02:30Z",
            super::ghost_grace_with_stall(90, 200),
            |_| false,
            |_, _| false,
            |_| None,
        )
        .unwrap();
        assert!(
            cleaned.is_empty(),
            "the coordinator was not listening for most of that window"
        );

        // Same heartbeat age, healthy cycle: still detected.
        let mut registry = running_task_registry("claim-1");
        let cleaned = cleanup_dead_runtime_tasks_in_registry_with(
            &mut registry,
            "2026-02-21T00:02:30Z",
            super::ghost_grace_with_stall(90, 0),
            |_| false,
            |_, _| false,
            |_| None,
        )
        .unwrap();
        assert_eq!(
            cleaned.len(),
            1,
            "a genuinely silent performer is still caught"
        );
    }

    // ── A reclaimed task must never lose the pointer to committed work ─────
    //
    // Requeuing clears `task.worktree`, and that attachment is the only record
    // of which branch holds the task's commits. Once cleared the work is
    // reachable only through reflogs, and later recovery steps can no longer
    // attribute it to the task -- an abandonment tag for it comes out labelled
    // `unknown-task`.

    #[test]
    fn a_dead_task_with_committed_work_is_blocked_not_requeued() {
        let mut registry = running_task_registry("claim-1");
        let cleaned = cleanup_dead_runtime_tasks_in_registry_with(
            &mut registry,
            "2026-02-21T00:10:00Z",
            60,
            |_| false,                    // process genuinely gone
            |_, _| false,                 // no result recorded: a real ghost
            |_| Some("unmerged commits"), // ...but its branch holds unmerged commits
        )
        .unwrap();

        assert_eq!(cleaned.len(), 1);
        assert_eq!(cleaned[0].new_state, "blocked");
        assert_eq!(registry["tasks"][0]["state"], "blocked");
        assert_eq!(
            registry["tasks"][0]["worktree"]["branch"], "ai/codex/worker-01",
            "the branch pointer must survive so the commits can be found"
        );
        let detail = registry["tasks"][0]["task_runtime"]["last_error"]
            .as_str()
            .unwrap_or_default();
        assert!(
            detail.contains("ai/codex/worker-01") && detail.contains("unmerged"),
            "the reason must name the branch at risk: {detail}"
        );
    }

    #[test]
    fn a_dead_task_with_nothing_committed_is_still_requeued() {
        // The guard must not stop ordinary reclamation: with no commits on the
        // branch the attachment records nothing worth keeping.
        let mut registry = running_task_registry("claim-1");
        let cleaned = cleanup_dead_runtime_tasks_in_registry_with(
            &mut registry,
            "2026-02-21T00:10:00Z",
            60,
            |_| false,
            |_, _| false,
            |_| None, // branch has no commits ahead of base
        )
        .unwrap();

        assert_eq!(cleaned.len(), 1);
        assert_eq!(cleaned[0].new_state, "todo");
        assert_eq!(registry["tasks"][0]["state"], "todo");
        assert!(registry["tasks"][0]["worktree"].is_null());
    }

    #[test]
    fn a_dead_task_with_no_branch_is_never_asked_about_commits() {
        // Nothing to preserve, and no branch to ask about.
        let mut registry = json!({
            "tasks": [{
                "id":"T-NOBRANCH",
                "state":"claimed",
                "task_runtime":{
                    "status":"running",
                    "current_phase":"dev",
                    "pid":999,
                    "claim_id":"claim-1",
                    "last_heartbeat":"2026-02-21T00:00:00Z"
                }
            }]
        });
        let mut asked = false;
        let cleaned = cleanup_dead_runtime_tasks_in_registry_with(
            &mut registry,
            "2026-02-21T00:10:00Z",
            60,
            |_| false,
            |_, _| false,
            |_| {
                asked = true;
                Some("retained work")
            },
        )
        .unwrap();

        assert_eq!(cleaned[0].new_state, "todo");
        assert!(!asked, "no branch means no git comparison is needed");
    }

    #[test]
    fn cleanup_dead_runtime_tasks_resets_claimed_dev_to_todo() {
        let mut registry = json!({
            "tasks": [{
                "id":"T4",
                "state":"claimed",
                "assignee":"agentA",
                "task_runtime":{
                    "status":"running",
                    "current_phase":"dev",
                    "pid":999
                }
            }]
        });
        let cleaned = cleanup_dead_runtime_tasks_in_registry_with(
            &mut registry,
            "2026-02-21T00:00:00Z",
            0,
            |_| false,
            |_, _| false,
            |_| None,
        )
        .unwrap();
        assert_eq!(cleaned.len(), 1);
        assert_eq!(registry["tasks"][0]["state"], "todo");
        assert!(registry["tasks"][0]["assignee"].is_null());
        assert_eq!(registry["tasks"][0]["task_runtime"]["status"], "stale");
        assert!(registry["tasks"][0]["task_runtime"]["pid"].is_null());
    }

    #[test]
    fn cleanup_dead_runtime_tasks_respects_recent_heartbeat_grace() {
        let mut registry = json!({
            "tasks": [{
                "id":"T4b",
                "state":"claimed",
                "assignee":"agentA",
                "task_runtime":{
                    "status":"running",
                    "current_phase":"dev",
                    "pid":999,
                    "last_heartbeat":"2026-02-21T00:00:30Z"
                }
            }]
        });
        let cleaned = cleanup_dead_runtime_tasks_in_registry_with(
            &mut registry,
            "2026-02-21T00:01:00Z",
            60,
            |_| false,
            |_, _| false,
            |_| None,
        )
        .unwrap();
        assert_eq!(cleaned.len(), 0);
        assert_eq!(registry["tasks"][0]["state"], "claimed");
        assert_eq!(registry["tasks"][0]["task_runtime"]["status"], "running");
        assert_eq!(registry["tasks"][0]["task_runtime"]["pid"], 999);
    }

    #[test]
    fn fsm_rejects_skipping_review_phase() {
        // Applying a fix transition on an in_progress task should fail
        // because fix is only valid from changes_requested state.
        let mut task = json!({"id":"T5","state":"in_progress","task_runtime":{"status":"running"}});
        let err = apply_phase_success(
            &mut task,
            PhaseTransition {
                mode: "fix",
                next_state: WorkflowState::PrOpen,
                runtime_phase: "fix",
            },
            "2026-02-21T00:00:00Z",
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("Invalid coordinator FSM transition"),
            "unexpected error: {}",
            err
        );
    }

    // ── Normalizer boundary tests (registry-independent) ─────────────
    // Tests that require a real normalizer registry live in
    // `registry/tests/engine_normalizer.rs` where all adapter crates
    // are linked and NormalizerRegistry::from_inventory() is populated.

    #[test]
    fn unknown_tool_falls_back_to_e101() {
        // No normalizer registered for "agentic-x" → caller's E101 used.
        let task_json = json!({
            "id": "TN1",
            "state": "claimed",
            "tool": "agentic-x",
            "task_runtime": { "status": "running", "pid": 1 }
        });
        let input = JobCompletionInput {
            success: false,
            attempt: 1,
            max_attempts: 1,
            timed_out: false,
            phase_timeout_seconds: 300,
            elapsed_seconds: 10,
            status_text: "performer exited with error".to_string(),
            completion_kind: None,
            error_code: None,
            error_origin: None,
            error_message: None,
            result_explanation: None,
            unmet_preconditions: Vec::new(),
            auto_retry_error_codes: Vec::new(),
            auto_retry_max: 0,
            backoff_base_seconds: 30,
            backoff_max_seconds: 300,
            normalizer_input: Some(NormalizerInput {
                exit_code: 1,
                stderr: "some unexpected error text".to_string(),
                stdout: String::new(),
            }),
        };
        let mut task_val = task_json;
        apply_job_completion(
            &mut task_val,
            &input,
            &NormalizerRegistry::empty(),
            "2026-02-21T00:00:00Z",
        );
        assert_eq!(task_val["task_runtime"]["last_error_code"], "E101");
        assert!(task_val["task_runtime"]["tool_error"].is_null());
    }

    #[test]
    fn normalizer_not_invoked_when_normalizer_input_is_none() {
        // Legacy path: no normalizer_input → caller's error_code wins.
        let mut task_val = json!({
            "id": "TN2",
            "state": "claimed",
            "tool": "claude",
            "task_runtime": { "status": "running" }
        });
        let out = apply_job_completion(
            &mut task_val,
            &JobCompletionInput {
                success: false,
                attempt: 1,
                max_attempts: 1,
                timed_out: false,
                phase_timeout_seconds: 300,
                elapsed_seconds: 5,
                status_text: "performer failed".to_string(),
                completion_kind: None,
                error_code: Some("E201".to_string()),
                error_origin: Some("runner".to_string()),
                error_message: Some("auth error".to_string()),
                result_explanation: None,
                unmet_preconditions: Vec::new(),
                auto_retry_error_codes: Vec::new(),
                auto_retry_max: 0,
                backoff_base_seconds: 30,
                backoff_max_seconds: 300,
                normalizer_input: None,
            },
            &NormalizerRegistry::empty(),
            "2026-02-21T00:00:00Z",
        );
        assert_eq!(out.status_label, "failed");
        assert_eq!(task_val["task_runtime"]["last_error_code"], "E201");
        assert!(out.tool_error.is_none());
    }

    // ── L4-SES-001: session preservation on error ──────────────────────

    fn make_error_completion_input(kind: PerformerCompletionKind) -> JobCompletionInput {
        JobCompletionInput {
            success: true,
            attempt: 1,
            max_attempts: 1,
            timed_out: false,
            phase_timeout_seconds: 300,
            elapsed_seconds: 5,
            status_text: "performer reported error".to_string(),
            completion_kind: Some(kind),
            error_code: None,
            error_origin: None,
            error_message: None,
            result_explanation: None,
            unmet_preconditions: Vec::new(),
            auto_retry_error_codes: Vec::new(),
            auto_retry_max: 0,
            backoff_base_seconds: 30,
            backoff_max_seconds: 300,
            normalizer_input: None,
        }
    }

    #[test]
    fn error_with_changes_preserves_session_id_in_runtime() {
        // Healthy worktree + committed progress should keep the same worktree
        // attached so the retry can continue from existing commits.
        let repo = make_repo_with_commit_ahead("main");
        let wt = repo.to_string_lossy().to_string();
        let mut task_val = json!({
            "id": "SES1",
            "state": "claimed",
            "tool": "claude",
            "worktree": {
                "worktree_path": wt,
                "base_branch": "main",
                "session_id": "claude-session-abc"
            },
            "task_runtime": { "status": "running", "pid": 42 }
        });
        let out = apply_job_completion(
            &mut task_val,
            &make_error_completion_input(PerformerCompletionKind::ErrorWithChanges),
            &NormalizerRegistry::empty(),
            "2026-04-12T00:00:00Z",
        );
        assert_eq!(out.status_label, "error_with_changes");
        assert_eq!(
            task_val["worktree"]["worktree_path"],
            repo.to_string_lossy().to_string()
        );
        // Task reset to todo for retry.
        assert_eq!(task_val["state"], "todo");
        // Session preserved in runtime.
        assert_eq!(
            task_val["task_runtime"]["last_session_id"],
            "claude-session-abc"
        );
        assert_eq!(task_val["task_runtime"]["last_session_tool"], "claude");
        let _ = fs::remove_dir_all(&repo);
    }

    /// Parking a task for same-worktree retry must advance the attempt counter.
    /// The selector uses it to bound how many times the task is re-dispatched;
    /// without it a task that keeps failing would be eligible forever.
    #[test]
    fn error_with_changes_counts_the_attempt_when_keeping_the_worktree() {
        let repo = make_repo_with_commit_ahead("main");
        // A failed performer may have staged and untracked work with no new commit.
        run_git(&repo, &["reset", "--soft", "main"]);
        fs::write(repo.join("notes.txt"), "untracked work").unwrap();
        let wt = repo.to_string_lossy().to_string();
        let mut task_val = json!({
            "id": "RETRY-COUNT-1",
            "state": "claimed",
            "tool": "codex",
            "worktree": { "worktree_path": wt, "branch": "ai/codex/worker-01", "base_branch": "main" },
            "task_runtime": { "status": "running", "pid": 42, "retries": 0 }
        });
        apply_job_completion(
            &mut task_val,
            &make_error_completion_input(PerformerCompletionKind::ErrorWithChanges),
            &NormalizerRegistry::empty(),
            "2026-04-12T00:00:00Z",
        );
        assert_eq!(task_val["state"], "todo");
        assert_eq!(task_val["task_runtime"]["status"], "failed");
        assert_eq!(
            task_val["task_runtime"]["retries"], 1,
            "same-worktree park must count as an attempt"
        );

        // And the parked task is exactly what the selector recognises.
        let task: crate::coordinator::model::Task =
            serde_json::from_value(task_val).expect("typed task");
        assert!(task.is_awaiting_same_worktree_retry());
        let _ = fs::remove_dir_all(&repo);
    }

    /// The tool's own account of why it stopped must reach the *typed* error
    /// fields. `result_explanation` lives in the runtime's serialized payload,
    /// which later writes overwrite, so failures were routinely recorded with
    /// nothing but the generic "Tool execution failed…" line.
    #[test]
    fn tool_explanation_is_surfaced_in_last_error_message() {
        let repo = make_repo_with_commit_ahead("main");
        let wt = repo.to_string_lossy().to_string();
        let mut task_val = json!({
            "id": "EXP-1",
            "state": "claimed",
            "tool": "codex",
            "worktree": { "worktree_path": wt, "branch": "ai/codex/worker-01" },
            "task_runtime": { "status": "running", "retries": 0 }
        });
        let mut input = make_error_completion_input(PerformerCompletionKind::ErrorWithChanges);
        input.result_explanation =
            Some("pnpm test and pnpm build fail for unrelated pre-existing reasons".to_string());

        let out = apply_job_completion(
            &mut task_val,
            &input,
            &NormalizerRegistry::empty(),
            "2026-04-12T00:00:00Z",
        );

        let message = task_val["task_runtime"]["last_error_message"]
            .as_str()
            .unwrap_or_default();
        assert!(
            message.contains("unrelated pre-existing reasons"),
            "the explanation must reach last_error_message: {message}"
        );
        assert_eq!(task_val["task_runtime"]["last_error_code"], "E104");
        assert_eq!(task_val["task_runtime"]["last_error_origin"], "tool");
        assert!(
            out.detail.contains("unrelated pre-existing reasons"),
            "the emitted detail must carry it too: {}",
            out.detail
        );
        let _ = fs::remove_dir_all(&repo);
    }

    /// A tool that omits the explanation must not produce a failure with no
    /// recorded reason — the omission itself is recorded.
    #[test]
    fn a_missing_explanation_is_recorded_as_missing() {
        let mut task_val = json!({
            "id": "EXP-2",
            "state": "claimed",
            "tool": "codex",
            "worktree": { "worktree_path": "/tmp/wt-exp2" },
            "task_runtime": { "status": "running" }
        });
        apply_job_completion(
            &mut task_val,
            &make_error_completion_input(PerformerCompletionKind::ErrorWithoutChanges),
            &NormalizerRegistry::empty(),
            "2026-04-12T00:00:00Z",
        );
        let message = task_val["task_runtime"]["last_error_message"]
            .as_str()
            .unwrap_or_default();
        assert!(
            message.contains("no explanation provided"),
            "an unexplained failure must say so: {message}"
        );
        assert_eq!(task_val["task_runtime"]["last_error_code"], "E105");
    }

    /// Once the same-worktree budget is spent the task must be `blocked`, not
    /// `todo`. A `todo` task holding a worktree past its budget is not
    /// selectable, so it would sit unschedulable while looking healthy and the
    /// run would end with a misleading "made no progress" error.
    #[test]
    fn error_with_changes_blocks_once_the_retry_budget_is_exhausted() {
        let repo = make_repo_with_commit_ahead("main");
        let wt = repo.to_string_lossy().to_string();
        let mut task_val = json!({
            "id": "BUDGET-1",
            "state": "claimed",
            "tool": "codex",
            "worktree": { "worktree_path": wt, "branch": "ai/codex/worker-01", "base_branch": "main" },
            // Already parked once; max_attempts in the input below is 1.
            "task_runtime": { "status": "running", "pid": 42, "retries": 1 }
        });
        let out = apply_job_completion(
            &mut task_val,
            &make_error_completion_input(PerformerCompletionKind::ErrorWithChanges),
            &NormalizerRegistry::empty(),
            "2026-04-12T00:00:00Z",
        );

        assert_eq!(task_val["state"], "blocked", "must not go back to todo");
        assert_eq!(out.status_label, "retry_budget_exhausted");
        assert!(!out.should_retry);
        assert_eq!(task_val["task_runtime"]["last_error_code"], "E902");

        // The branch is named so the operator can find the unmerged work.
        let detail = task_val["task_runtime"]["last_error"]
            .as_str()
            .unwrap_or_default();
        assert!(detail.contains("ai/codex/worker-01"), "got: {detail}");
        assert!(detail.contains("retry budget exhausted"), "got: {detail}");

        assert!(
            detail.contains("attempts=2 (initial=1, retries=1)"),
            "got: {detail}"
        );

        // Worktree stays attached: the commits are still there to recover.
        assert_eq!(task_val["worktree"]["branch"], "ai/codex/worker-01");
        assert_eq!(
            task_val["task_runtime"]["completion_kind"], "error_with_changes",
            "the reason for blocking must remain visible"
        );
        let _ = fs::remove_dir_all(&repo);
    }

    /// Full lifecycle: first failure parks for retry, second blocks. Nothing in
    /// between leaves the task in an unschedulable `todo` state.
    #[test]
    fn same_worktree_retry_goes_park_then_block_never_stuck_todo() {
        let repo = make_repo_with_commit_ahead("main");
        let wt = repo.to_string_lossy().to_string();
        let mut task_val = json!({
            "id": "BUDGET-2",
            "state": "claimed",
            "tool": "codex",
            "worktree": { "worktree_path": wt, "branch": "ai/codex/worker-02", "base_branch": "main" },
            "task_runtime": { "status": "running", "retries": 0 }
        });

        // Attempt 1 -> parked for retry, still dispatchable.
        apply_job_completion(
            &mut task_val,
            &make_error_completion_input(PerformerCompletionKind::ErrorWithChanges),
            &NormalizerRegistry::empty(),
            "2026-04-12T00:00:00Z",
        );
        assert_eq!(task_val["state"], "todo");
        assert_eq!(task_val["task_runtime"]["retries"], 1);
        let parked: crate::coordinator::model::Task =
            serde_json::from_value(task_val.clone()).expect("typed");
        assert!(
            parked.is_awaiting_same_worktree_retry(),
            "the parked task must be recognisable as resumable"
        );

        // Attempt 2 -> budget spent, blocked.
        task_val["state"] = json!("claimed");
        task_val["task_runtime"]["status"] = json!("running");
        apply_job_completion(
            &mut task_val,
            &make_error_completion_input(PerformerCompletionKind::ErrorWithChanges),
            &NormalizerRegistry::empty(),
            "2026-04-12T00:01:00Z",
        );
        assert_eq!(task_val["state"], "blocked");
        let _ = fs::remove_dir_all(&repo);
    }

    /// Without commits the worktree is dropped, but the re-dispatch still counts
    /// against the task retry budget.
    #[test]
    fn error_without_changes_counts_a_task_retry() {
        let mut task_val = json!({
            "id": "RETRY-COUNT-2",
            "state": "claimed",
            "tool": "codex",
            "worktree": { "worktree_path": "/tmp/wt-none" },
            "task_runtime": { "status": "running", "retries": 0 }
        });
        apply_job_completion(
            &mut task_val,
            &make_error_completion_input(PerformerCompletionKind::ErrorWithoutChanges),
            &NormalizerRegistry::empty(),
            "2026-04-12T00:00:00Z",
        );
        assert_eq!(task_val["state"], "todo");
        assert!(task_val["worktree"].is_null(), "worktree must be released");
        assert_eq!(task_val["task_runtime"]["retries"], 1);
    }

    #[test]
    fn error_without_changes_blocks_once_the_retry_budget_is_exhausted() {
        let mut task_val = json!({
            "id": "BUDGET-NO-CHANGES-1",
            "state": "claimed",
            "tool": "codex",
            "worktree": { "worktree_path": "/tmp/wt-no-changes" },
            "task_runtime": { "status": "running", "pid": 42, "retries": 1 }
        });

        let out = apply_job_completion(
            &mut task_val,
            &make_error_completion_input(PerformerCompletionKind::ErrorWithoutChanges),
            &NormalizerRegistry::empty(),
            "2026-04-12T00:01:00Z",
        );

        assert_eq!(task_val["state"], "blocked");
        assert_eq!(task_val["task_runtime"]["status"], "failed");
        assert_eq!(task_val["task_runtime"]["last_error_code"], "E902");
        assert_eq!(
            task_val["task_runtime"]["completion_kind"],
            "error_without_changes"
        );
        assert!(task_val["worktree"].is_null());
        assert_eq!(out.status_label, "retry_budget_exhausted");
        assert!(!out.should_retry);
        assert!(out.detail.contains("retry budget exhausted"));
        assert!(!out.detail.contains("same worktree"));
    }

    #[test]
    fn preflight_preserves_assignment_and_native_condition_without_spending_an_attempt() {
        let mut task = json!({"id":"PRE","state":"claimed","tool":"test","worktree":{"worktree_path":"worker-01","branch":"feature"},"task_runtime":{"status":"running","retries":0}});
        let mut input = make_error_completion_input(PerformerCompletionKind::PreconditionUnmet);
        input.success = false;
        input.error_code = Some("E903".into());
        input.error_origin = Some("checkpoint_preflight".into());
        input.unmet_preconditions = vec!["MACC_SESSION_AUTHORITY_BUSY: holder pid=123".into()];
        apply_job_completion(
            &mut task,
            &input,
            &NormalizerRegistry::empty(),
            "2026-08-30T10:00:00Z",
        );
        let task: crate::coordinator::model::Task = serde_json::from_value(task).unwrap();
        assert!(crate::session_store::checkpoints::recovery::prelaunch_block(&task));
        assert_eq!(task.worktree_path(), Some("worker-01"));
        assert_eq!(task.task_runtime.retries_count(), 0);
        assert!(task
            .task_runtime
            .last_error_message
            .unwrap()
            .contains("holder pid=123"));
    }

    #[test]
    fn precondition_unmet_blocks_immediately_without_retry() {
        let mut task = json!({
            "id":"GATED","state":"claimed","tool":"codex",
            "task_runtime":{"status":"running","retries":0}
        });
        let mut input = make_error_completion_input(PerformerCompletionKind::PreconditionUnmet);
        input.success = false;
        input.result_explanation = Some("acceptance verdict is rejected".to_string());

        let out = apply_job_completion(
            &mut task,
            &input,
            &NormalizerRegistry::empty(),
            "2026-08-30T10:00:00Z",
        );

        assert_eq!(task["state"], "blocked");
        assert_eq!(task["task_runtime"]["last_error_code"], "E903");
        assert_eq!(task["task_runtime"]["retries"].as_i64().unwrap_or(0), 0);
        assert_eq!(out.status_label, "precondition_unmet");
    }

    /// The review phase starts while the task is still recorded in `testing`;
    /// a changes-requested verdict from there must be applied, not abort the run.
    #[test]
    fn a_changes_requested_review_is_applied_from_testing() {
        let mut registry = json!({"tasks":[{
            "id":"L4L-BASELINE-001","state":"testing",
            "task_runtime":{"status":"phase_done","current_phase":"test"}
        }]});
        apply_phase_outcome_in_registry(
            &mut registry,
            "L4L-BASELINE-001",
            "review",
            PhaseTransition {
                mode: "review",
                next_state: WorkflowState::Reviewing,
                runtime_phase: "review",
            },
            Some(ReviewVerdict::ChangesRequested),
            None,
            "2026-10-14T14:30:10Z",
        )
        .expect("a legitimate review verdict never aborts the run");
        let task = &registry["tasks"][0];
        assert_eq!(task["state"], "changes_requested");
        assert_eq!(task["task_runtime"]["review_cycles"], 1);
    }

    /// Any other outcome the FSM cannot apply blocks only that task (E910),
    /// with an explanation, instead of failing the whole coordinator run.
    #[test]
    fn an_unapplicable_phase_outcome_blocks_the_task_instead_of_the_run() {
        let mut registry = json!({"tasks":[{
            "id":"T-1","state":"pr_open",
            "worktree":{"worktree_path":"/tmp/wt","branch":"ai/codex/worker-01"},
            "task_runtime":{"status":"phase_done"}
        }]});
        apply_phase_outcome_in_registry(
            &mut registry,
            "T-1",
            "review",
            PhaseTransition {
                mode: "review",
                next_state: WorkflowState::Reviewing,
                runtime_phase: "review",
            },
            Some(ReviewVerdict::ChangesRequested),
            None,
            "2026-10-14T14:30:10Z",
        )
        .expect("the run continues");
        let task = &registry["tasks"][0];
        assert_eq!(task["state"], "blocked");
        assert_eq!(task["task_runtime"]["last_error_code"], "E910");
        assert_eq!(task["worktree"]["branch"], "ai/codex/worker-01");
        let message = task["task_runtime"]["last_error_message"].as_str().unwrap();
        assert!(
            message.contains("could not be applied from state 'pr_open'"),
            "{message}"
        );
        assert!(message.contains("unblock-task --task T-1"), "{message}");
    }

    /// A precondition whose fix is in another module's source is flagged as
    /// out of scope, so the operator and the supervisor see a repair is
    /// needed rather than a retry.
    #[test]
    fn a_precondition_fixed_outside_the_change_scope_is_flagged() {
        let mut task = json!({
            "id":"WEB-UI-005","state":"claimed","tool":"claude",
            "change_scope":{"allowed_paths":["apps/web/**"]},
            "task_runtime":{"status":"running","retries":0}
        });
        let mut input = make_error_completion_input(PerformerCompletionKind::PreconditionUnmet);
        input.success = false;
        input.unmet_preconditions =
            vec!["apps/api/src/routes/session.ts must declare the web audience".to_string()];

        let out = apply_job_completion(
            &mut task,
            &input,
            &NormalizerRegistry::empty(),
            "2026-08-30T10:00:00Z",
        );

        assert_eq!(
            task["task_runtime"]["out_of_scope_fix"]["paths"],
            json!(["apps/api/src/routes/session.ts"])
        );
        let message = task["task_runtime"]["last_error_message"].as_str().unwrap();
        assert!(
            message.starts_with("Task WEB-UI-005 cannot be implemented"),
            "{message}"
        );
        assert!(
            message.contains("outside WEB-UI-005's change scope"),
            "{message}"
        );
        assert!(out.detail.contains("not a retry of WEB-UI-005"));
    }

    /// A quota cooldown recorded on an earlier attempt must not outlive a
    /// later attempt where the tool ran and answered.
    #[test]
    fn a_non_quota_outcome_clears_the_stale_throttle_state() {
        let mut task = json!({
            "id":"WEB-UI-005","state":"claimed","tool":"claude",
            "task_runtime":{
                "status":"running","retries":0,
                "delayed_until":"2026-08-31T10:00:00Z",
                "throttle_state":{"tool_id":"claude","throttled_until":1788170400,"backoff_seconds":86400}
            }
        });
        let mut input = make_error_completion_input(PerformerCompletionKind::PreconditionUnmet);
        input.success = false;
        input.unmet_preconditions = vec!["the API audience must include web".to_string()];

        apply_job_completion(
            &mut task,
            &input,
            &NormalizerRegistry::empty(),
            "2026-08-30T10:00:00Z",
        );

        assert_eq!(task["state"], "blocked");
        assert!(task["task_runtime"].get("throttle_state").is_none());
        assert!(task["task_runtime"]["delayed_until"].is_null());
    }

    #[test]
    fn a_waiting_approval_gate_keeps_the_run_alive_instead_of_aborting() {
        // One dependant in todo, nothing active, a gate waiting for humans.
        // Without the approval rule this is "no progress for N cycles" and the
        // run aborts; with it the run idles until someone decides.
        let mut controller = CoordinatorRunController::new(ControlPlaneLoopConfig {
            timeout: None,
            max_no_progress_cycles: 3,
        });
        let counts = CoordinatorCounts {
            total: 3,
            todo: 1,
            active: 0,
            blocked: 0,
            merged: 1,
            waiting_approval: 1,
        };
        for _ in 0..10 {
            let decision = controller
                .on_cycle_counts(counts, None)
                .expect("a waiting approval must never abort the run");
            assert_eq!(decision, ControlPlaneDecision::Continue);
        }
        // Once the quorum is met and nothing waits, normal stall rules apply again.
        let mut stuck = counts;
        stuck.waiting_approval = 0;
        let mut aborted = false;
        for _ in 0..10 {
            if controller.on_cycle_counts(stuck, None).is_err() {
                aborted = true;
                break;
            }
        }
        assert!(
            aborted,
            "stall detection must resume when nothing waits for approval"
        );
    }

    #[test]
    fn precondition_unmet_records_the_conditions_as_cannot_be_implemented() {
        // The GTransport SEC-API-003 case: codex listed the unmet conditions,
        // MACC stored only "tool execution failed". The recorded message must
        // now carry the list, and the list must persist on the task itself.
        let mut task = json!({
            "id":"SEC-API-003","state":"claimed","tool":"codex",
            "task_runtime":{"status":"running","retries":0}
        });
        let mut input = make_error_completion_input(PerformerCompletionKind::PreconditionUnmet);
        input.success = false;
        input.status_text = "tool execution failed".to_string();
        input.result_explanation = Some(
            "Required approval and recovery-code data-model decisions remain unresolved."
                .to_string(),
        );
        input.unmet_preconditions = vec![
            "SEC-CR-001 is still explicitly pending Product Owner and lead architect approval."
                .to_string(),
            "Recovery-code persistence remains undecided and has no database entity.".to_string(),
        ];

        let out = apply_job_completion(
            &mut task,
            &input,
            &NormalizerRegistry::empty(),
            "2026-09-21T09:48:09Z",
        );

        assert_eq!(task["state"], "blocked");
        assert!(!out.should_retry);
        assert_eq!(task["task_runtime"]["last_error_code"], "E903");
        assert_eq!(task["task_runtime"]["last_error_origin"], "precondition");
        let message = task["task_runtime"]["last_error_message"]
            .as_str()
            .expect("message recorded");
        assert!(
            message.starts_with("Task SEC-API-003 cannot be implemented because the following preconditions are not satisfied:"),
            "{message}"
        );
        assert!(message.contains("- SEC-CR-001 is still explicitly pending"));
        assert!(message.contains("- Recovery-code persistence remains undecided"));
        assert!(
            !message.contains("tool execution failed"),
            "a correct stop must not be recorded as a tool failure: {message}"
        );
        let stored = task["task_runtime"]["unmet_preconditions"]
            .as_array()
            .expect("list persisted on the task");
        assert_eq!(stored.len(), 2);
    }

    #[test]
    fn explained_error_without_changes_is_not_retried() {
        let mut task = json!({
            "id":"DETERMINISTIC","state":"claimed","tool":"codex",
            "task_runtime":{"status":"running","retries":0}
        });
        let mut input = make_error_completion_input(PerformerCompletionKind::ErrorWithoutChanges);
        input.result_explanation = Some("required external evidence is absent".to_string());

        apply_job_completion(
            &mut task,
            &input,
            &NormalizerRegistry::empty(),
            "2026-08-30T10:00:00Z",
        );

        assert_eq!(task["state"], "blocked");
        assert_eq!(task["task_runtime"]["last_error_code"], "E906");
        assert_eq!(task["task_runtime"]["retries"].as_i64().unwrap_or(0), 0);
    }

    #[test]
    fn identical_explanation_trips_the_retry_circuit_breaker() {
        let mut task = json!({
            "id":"REPEATED","state":"claimed","tool":"codex",
            "task_runtime":{
                "status":"running","retries":1,
                "result_explanation":"same deterministic refusal"
            }
        });
        let mut input = make_error_completion_input(PerformerCompletionKind::ErrorWithChanges);
        input.result_explanation = Some("same deterministic refusal".to_string());

        let out = apply_job_completion(
            &mut task,
            &input,
            &NormalizerRegistry::empty(),
            "2026-08-30T10:00:00Z",
        );

        assert_eq!(task["state"], "blocked");
        assert_eq!(task["task_runtime"]["last_error_code"], "E907");
        assert!(out.detail.contains("identical explanation repeated"));
    }

    #[test]
    fn error_with_changes_prefers_active_session_chain_over_claim_session() {
        let mut task_val = json!({
            "id": "SES1B",
            "state": "claimed",
            "tool": "codex",
            "worktree": {
                "worktree_path": "/tmp/wt-ses1b",
                "session_id": "coordinator-L4-SES-002-2026"
            },
            "task_runtime": {
                "status": "running",
                "active_session_id": "codex-session-real"
            }
        });
        apply_job_completion(
            &mut task_val,
            &make_error_completion_input(PerformerCompletionKind::ErrorWithChanges),
            &NormalizerRegistry::empty(),
            "2026-04-12T00:00:00Z",
        );
        assert_eq!(
            task_val["task_runtime"]["last_session_id"],
            "codex-session-real"
        );
        assert_eq!(task_val["task_runtime"]["last_session_tool"], "codex");
    }

    #[test]
    fn error_without_changes_preserves_session_id_in_runtime() {
        // Same guarantee for error_without_changes.
        let mut task_val = json!({
            "id": "SES2",
            "state": "claimed",
            "tool": "codex",
            "worktree": {
                "worktree_path": "/tmp/wt-ses2",
                "session_id": "codex-session-xyz"
            },
            "task_runtime": { "status": "running" }
        });
        apply_job_completion(
            &mut task_val,
            &make_error_completion_input(PerformerCompletionKind::ErrorWithoutChanges),
            &NormalizerRegistry::empty(),
            "2026-04-12T00:00:00Z",
        );
        assert!(task_val["worktree"].is_null());
        assert_eq!(
            task_val["task_runtime"]["last_session_id"],
            "codex-session-xyz"
        );
        assert_eq!(task_val["task_runtime"]["last_session_tool"], "codex");
    }

    #[test]
    fn error_with_changes_no_session_does_not_overwrite_prior_preserved() {
        // When the worktree has no session_id (e.g. was never set), the existing
        // last_session_id in the runtime must not be cleared.
        let mut task_val = json!({
            "id": "SES3",
            "state": "claimed",
            "tool": "claude",
            "worktree": { "worktree_path": "/tmp/wt-ses3" },
            "task_runtime": {
                "status": "running",
                "last_session_id": "claude-session-prev",
                "last_session_tool": "claude"
            }
        });
        apply_job_completion(
            &mut task_val,
            &make_error_completion_input(PerformerCompletionKind::ErrorWithChanges),
            &NormalizerRegistry::empty(),
            "2026-04-12T00:00:00Z",
        );
        // No new session to preserve; prior value must remain unchanged.
        assert_eq!(
            task_val["task_runtime"]["last_session_id"],
            "claude-session-prev"
        );
        assert_eq!(task_val["task_runtime"]["last_session_tool"], "claude");
    }

    #[test]
    fn error_with_changes_keeps_the_assignment_while_git_is_locked() {
        let repo = make_repo_with_commit_ahead("main");
        fs::write(repo.join(".git/index.lock"), "").expect("write index lock");
        let mut task_val = json!({
            "id": "SES4",
            "state": "claimed",
            "tool": "claude",
            "worktree": {
                "worktree_path": repo.to_string_lossy().to_string(),
                "base_branch": "main",
                "session_id": "claude-session-unhealthy"
            },
            "task_runtime": { "status": "running" }
        });

        apply_job_completion(
            &mut task_val,
            &make_error_completion_input(PerformerCompletionKind::ErrorWithChanges),
            &NormalizerRegistry::empty(),
            "2026-04-12T00:00:00Z",
        );
        assert_eq!(
            task_val["worktree"]["worktree_path"],
            repo.to_str().unwrap()
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn error_with_changes_native_result_preserves_healthy_worktree() {
        let repo = make_repo_with_commit_ahead("main");
        let mut task_val = json!({
            "id": "SES5",
            "state": "claimed",
            "tool": "claude",
            "worktree": {
                "worktree_path": repo.to_string_lossy().to_string(),
                "base_branch": "main"
            },
            "task_runtime": { "status": "running" }
        });
        let out = apply_job_completion(
            &mut task_val,
            &JobCompletionInput {
                success: false,
                attempt: 1,
                max_attempts: 1,
                timed_out: false,
                phase_timeout_seconds: 300,
                elapsed_seconds: 5,
                status_text: "performer failed".to_string(),
                completion_kind: Some(PerformerCompletionKind::ErrorWithChanges),
                error_code: None,
                error_origin: None,
                error_message: None,
                result_explanation: None,
                unmet_preconditions: Vec::new(),
                auto_retry_error_codes: Vec::new(),
                auto_retry_max: 0,
                backoff_base_seconds: 30,
                backoff_max_seconds: 300,
                normalizer_input: Some(NormalizerInput {
                    exit_code: 1,
                    stderr: String::new(),
                    stdout: "MACC_TASK_RESULT: error_with_changes".to_string(),
                }),
            },
            &NormalizerRegistry::empty(),
            "2026-04-12T00:00:00Z",
        );
        assert_eq!(out.status_label, "error_with_changes");
        assert_eq!(
            task_val["worktree"]["worktree_path"],
            repo.to_string_lossy().to_string()
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn native_error_without_changes_respects_the_retry_budget() {
        let mut task_val = json!({
            "id": "BUDGET-STDOUT-NO-CHANGES",
            "state": "claimed",
            "tool": "claude",
            "worktree": { "worktree_path": "/tmp/wt-stdout-no-changes" },
            "task_runtime": { "status": "running", "retries": 1 }
        });
        let mut input = make_error_completion_input(PerformerCompletionKind::ErrorWithoutChanges);
        input.success = false;
        input.completion_kind = Some(PerformerCompletionKind::ErrorWithoutChanges);
        input.normalizer_input = Some(NormalizerInput {
            exit_code: 1,
            stderr: String::new(),
            stdout: "MACC_TASK_RESULT: error_without_changes".to_string(),
        });

        let out = apply_job_completion(
            &mut task_val,
            &input,
            &NormalizerRegistry::empty(),
            "2026-04-12T00:01:00Z",
        );

        assert_eq!(task_val["state"], "blocked");
        assert_eq!(out.status_label, "retry_budget_exhausted");
        assert!(!out.should_retry);
    }

    #[test]
    fn salvage_check_merged_marks_task_merged_and_skips_retry() {
        let task_id = "SALVAGE-MERGED-001";
        let (repo, branch, worktree) = make_salvage_repo("main", task_id, false);
        run_git(
            &worktree,
            &[
                "commit",
                "--allow-empty",
                "-m",
                "[macc:task SALVAGE-MERGED-001]",
            ],
        );
        run_git(&repo, &["merge", "--ff-only", &branch]);
        let delivered = crate::git::head_commit(&worktree).unwrap();
        let mut registry = json!({
            "tasks": [{
                "id": task_id,
                "state": "claimed",
                "base_branch": "main",
                "task_runtime": {
                    "status": "running",
                    "last_worktree_path": worktree.to_string_lossy().to_string(),
                    "last_branch": branch,
                    "completion_commit_sha": delivered
                }
            }],
            "resource_locks": {}
        });

        let result = salvage_check_in_registry(
            &mut registry,
            task_id,
            &repo,
            false,
            None,
            "2026-03-01T00:00:00Z",
            |_, _, _, _, _, _| {},
        )
        .expect("salvage check");

        assert_eq!(result, SalvageResult::Merged);
        assert_eq!(registry["tasks"][0]["state"], "merged");
        assert_eq!(registry["tasks"][0]["task_runtime"]["status"], "idle");
        let _ = fs::remove_dir_all(&worktree);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn salvage_check_conflict_proceeds_retry() {
        let task_id = "SALVAGE-CONFLICT-001";
        let (repo, branch, worktree) = make_salvage_repo("main", task_id, true);
        let mut registry = json!({
            "tasks": [{
                "id": task_id,
                "state": "claimed",
                "base_branch": "main",
                "task_runtime": {
                    "status": "running",
                    "last_worktree_path": worktree.to_string_lossy().to_string(),
                    "last_branch": branch
                }
            }],
            "resource_locks": {}
        });

        let result = salvage_check_in_registry(
            &mut registry,
            task_id,
            &repo,
            false,
            None,
            "2026-03-01T00:00:00Z",
            |_, _, _, _, _, _| {},
        )
        .expect("salvage check");

        assert_eq!(result, SalvageResult::NoCommitsProceedRetry);
        assert_eq!(registry["tasks"][0]["state"], "claimed");
        let _ = fs::remove_dir_all(&worktree);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn salvage_check_no_commits_proceeds_retry() {
        let repo = make_repo_with_commit_ahead("main");
        let mut registry = json!({
            "tasks": [{
                "id": "SALVAGE-NOCOMMITS-001",
                "state": "claimed",
                "base_branch": "main",
                "task_runtime": {
                    "status": "running",
                    "last_worktree_path": repo.to_string_lossy().to_string(),
                    "last_branch": "task/ipc-override"
                }
            }],
            "resource_locks": {}
        });

        let result = salvage_check_in_registry(
            &mut registry,
            "SALVAGE-NOCOMMITS-001",
            &repo,
            false,
            None,
            "2026-03-01T00:00:00Z",
            |_, _, _, _, _, _| {},
        )
        .expect("salvage check");

        assert_eq!(result, SalvageResult::NoCommitsProceedRetry);
        assert_eq!(registry["tasks"][0]["state"], "claimed");
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn apply_job_completion_error_preserves_last_worktree_metadata_before_clear() {
        let mut task = json!({
            "id":"T-LAST-WT",
            "state":"claimed",
            "worktree":{
                "worktree_path":"/tmp/salvage-wt",
                "branch":"task/T-LAST-WT",
                "base_branch":"main"
            },
            "task_runtime":{"status":"running","pid":123}
        });
        let out = apply_job_completion(
            &mut task,
            &JobCompletionInput {
                success: true,
                attempt: 1,
                max_attempts: 1,
                timed_out: false,
                phase_timeout_seconds: 0,
                elapsed_seconds: 1,
                status_text: "performer reported error".to_string(),
                completion_kind: Some(PerformerCompletionKind::ErrorWithoutChanges),
                error_code: None,
                error_origin: None,
                error_message: None,
                result_explanation: None,
                unmet_preconditions: Vec::new(),
                auto_retry_error_codes: Vec::new(),
                auto_retry_max: 0,
                backoff_base_seconds: 30,
                backoff_max_seconds: 300,
                normalizer_input: None,
            },
            &NormalizerRegistry::empty(),
            "2026-03-01T00:00:00Z",
        );

        assert_eq!(out.status_label, "error_without_changes");
        assert!(task["worktree"].is_null());
        assert_eq!(
            task["task_runtime"]["last_worktree_path"],
            "/tmp/salvage-wt"
        );
        assert_eq!(task["task_runtime"]["last_branch"], "task/T-LAST-WT");
    }
}
