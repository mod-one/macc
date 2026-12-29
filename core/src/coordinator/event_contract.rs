//! Closed v1 producer vocabulary. Snapshot readers keep string fields so
//! inspecting or migrating an older database never discards unknown evidence.
use super::{CoordinatorEventRecord, COORDINATOR_EVENT_SCHEMA_VERSION};
use crate::MaccError;

macro_rules! vocabulary {
    ($name:ident, $values:ident, $field:literal, { $($variant:ident => $wire:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
        pub enum $name {
            $(#[serde(rename = $wire)] $variant),+
        }

        pub const $values: &[&str] = &[$($wire),+];

        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $wire),+ }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                fmt.write_str(self.as_str())
            }
        }

        impl std::str::FromStr for $name {
            type Err = MaccError;

            fn from_str(value: &str) -> crate::Result<Self> {
                match value {
                    $($wire => Ok(Self::$variant),)+
                    _ => Err(MaccError::Validation(format!(
                        "Unknown coordinator event v1 {} '{value}'", $field
                    ))),
                }
            }
        }
    };
}

vocabulary!(EventKind, COORDINATOR_EVENT_TYPES_V1, "type", {
    CommandStart => "command_start",
    CommandEnd => "command_end",
    CommandError => "command_error",
    TaskTransition => "task_transition",
    TaskDispatched => "task_dispatched",
    PerformerComplete => "performer_complete",
    TaskBlocked => "task_blocked",
    DispatchComplete => "dispatch_complete",
    Started => "started",
    Progress => "progress",
    PhaseResult => "phase_result",
    CommitCreated => "commit_created",
    ReviewDone => "review_done",
    IntegrateDone => "integrate_done",
    Failed => "failed",
    Heartbeat => "heartbeat",
    TaskRuntimeRetry => "task_runtime_retry",
    TaskRuntimeRequeue => "task_runtime_requeue",
    TaskRuntimeStale => "task_runtime_stale",
    PhaseRetry => "phase_retry",
    PhaseSkipped => "phase_skipped",
    SessionReserved => "session_reserved",
    SessionReused => "session_reused",
    SessionReleased => "session_released",
    SessionResumeRejected => "session_resume_rejected",
    SessionRecoveredStale => "session_recovered_stale",
    EventsRotated => "events_rotated",
    EventsCompacted => "events_compacted",
    StorageSync => "storage_sync",
    StorageSyncOk => "storage_sync_ok",
    StorageSyncFailed => "storage_sync_failed",
    StorageSyncLatencyMs => "storage_sync_latency_ms",
    StorageMismatchCount => "storage_mismatch_count",
    TaskPhaseDurationSeconds => "task_phase_duration_seconds",
    TaskRetriesTotal => "task_retries_total",
    StaleRuntimeTotal => "stale_runtime_total",
    MergeFailTotal => "merge_fail_total",
    MergeFixAttemptTotal => "merge_fix_attempt_total",
    TaskRetryCount => "task_retry_count",
    TaskSloWarning => "task_slo_warning",
    TaskRuntimeOrphan => "task_runtime_orphan",
    LocalMergeFailed => "local_merge_failed",
    MergeWorkerStarted => "merge_worker_started",
    MergeWorkerComplete => "merge_worker_complete",
    ToolErrorClassified => "tool_error_classified",
    QuotaExhausted => "quota_exhausted",
    ToolFallback => "tool_fallback",
    ConcurrencyAdjusted => "concurrency_adjusted",
    DispatchLimitReached => "dispatch_limit_reached",
    DispatchSkipped => "dispatch_skipped",
    SanitizeDone => "sanitize_done",
    DispatchFailed => "dispatch_failed",
    SalvageAttempted => "salvage_attempted",
    SalvageMerged => "salvage_merged",
    SalvageFailed => "salvage_failed",
    MergeGateChecked => "merge_gate_checked",
    MergeGateMerged => "merge_gate_merged",
    BranchTaggedAbandoned => "branch_tagged_abandoned",
    SyncUnmergedBranchFound => "sync_unmerged_branch_found",
    SyncUnmergedBranchMerged => "sync_unmerged_branch_merged",
    WorktreeHealthCheckFailed => "worktree_health_check_failed",
    SyncUnmergedBranchDiscovered => "sync_unmerged_branch_discovered",
    SyncUnmergedBranchMergeFailed => "sync_unmerged_branch_merge_failed",
    ApprovalChangesRequested => "approval_changes_requested",
    ApprovalDecisionRecorded => "approval_decision_recorded",
    ApprovalExpired => "approval_expired",
    ApprovalInvalidated => "approval_invalidated",
    ApprovalRequested => "approval_requested",
    ApprovalUnverified => "approval_unverified",
    ApprovalWithdrawn => "approval_withdrawn",
    BranchCleanup => "branch_cleanup",
    CheckpointContextDrift => "checkpoint_context_drift",
    ConflictRepair => "conflict_repair",
    ContractViolation => "contract_violation",
    CoordinatorDiagnostic => "coordinator_diagnostic",
    CoordinatorHeartbeat => "coordinator_heartbeat",
    DecisionContextBudgetExceeded => "decision_context_budget_exceeded",
    DecisionWait => "decision_wait",
    DispatchPreparationFailed => "dispatch_preparation_failed",
    DispatchRetryLimitReached => "dispatch_retry_limit_reached",
    ForceKill => "force_kill",
    GateApproved => "gate_approved",
    GateDelegated => "gate_delegated",
    GateRejected => "gate_rejected",
    LoopBreakerTripped => "loop_breaker_tripped",
    MergeGateAttempt => "merge_gate_attempt",
    MergeGateNoBranch => "merge_gate_no_branch",
    MergeGateRetained => "merge_gate_retained",
    MergeHook => "merge_hook",
    OwnerStale => "owner_stale",
    OwnershipClaimed => "ownership_claimed",
    OwnershipHeartbeat => "ownership_heartbeat",
    OwnershipReleased => "ownership_released",
    PerformerLogsAggregated => "performer_logs_aggregated",
    PerformerLogsAggregationFailed => "performer_logs_aggregation_failed",
    PhaseDispatched => "phase_dispatched",
    PhaseOutcomeUnapplicable => "phase_outcome_unapplicable",
    PhaseOutputRecorded => "phase_output_recorded",
    PhaseResultStale => "phase_result_stale",
    PhaseSuspended => "phase_suspended",
    PhaseToolUnavailability => "phase_tool_unavailability",
    PrdQueueCompletedEntry => "prd_queue_completed_entry",
    PrdQueueContinued => "prd_queue_continued",
    PrdQueuePaused => "prd_queue_paused",
    PrdQueueRecovered => "prd_queue_recovered",
    PrdQueueStarted => "prd_queue_started",
    PrdQueueStopped => "prd_queue_stopped",
    PreconditionOutOfScope => "precondition_out_of_scope",
    ProcessRegistered => "process_registered",
    ResumeCheck => "resume_check",
    RetainedConflictDetected => "retained_conflict_detected",
    RetryPreflightFailed => "retry_preflight_failed",
    SalvageAttempt => "salvage_attempt",
    SalvageConflict => "salvage_conflict",
    SalvageNoCommits => "salvage_no_commits",
    SalvageSuccess => "salvage_success",
    ScopedPrdPreserved => "scoped_prd_preserved",
    ScopedPrdRestored => "scoped_prd_restored",
    ScopedPrdWorkerSkipped => "scoped_prd_worker_skipped",
    TakeoverAccepted => "takeover_accepted",
    TakeoverRejected => "takeover_rejected",
    TakeoverRequested => "takeover_requested",
    TakeoverTimeout => "takeover_timeout",
    TaskBlockedExternal => "task_blocked_external",
    TaskCompleted => "task_completed",
    TaskUnblocked => "task_unblocked",
    ViewerJoined => "viewer_joined",
    ViewerLeft => "viewer_left",
    WarmSlotReuse => "warm_slot_reuse",
    WorkerPreflightBlocked => "worker_preflight_blocked",
    WorktreeApplyFailed => "worktree_apply_failed",
    WorktreeOrphanCleaned => "worktree_orphan_cleaned",
    WorktreeOrphanCleanupFailed => "worktree_orphan_cleanup_failed",
    WorktreeResumed => "worktree_resumed",
    WorktreeRetained => "worktree_retained",
    WorktreeSwitch => "worktree_switch",
});

vocabulary!(EventPhase, COORDINATOR_EVENT_PHASES_V1, "phase", {
    Dev => "dev",
    Review => "review",
    Fix => "fix",
    Merge => "merge",
    Test => "test",
    Run => "run",
    Ownership => "ownership",
    Dispatch => "dispatch",
    Session => "session",
    Approval => "approval",
    Resume => "resume",
});

impl CoordinatorEventRecord {
    pub(crate) fn validate_performer_input(&self) -> Result<(), String> {
        self.validate_performer_runtime_event()?;
        self.validate_v1().map_err(|error| error.to_string())
    }

    /// Validate new producers and the public export, independently of the
    /// permissive storage decoder used for inspecting historical evidence.
    pub fn validate_v1(&self) -> crate::Result<()> {
        self.event_type.parse::<EventKind>()?;
        if let Some(phase) = &self.phase {
            phase.parse::<EventPhase>()?;
        }
        let invalid = |field: &str| {
            MaccError::Validation(format!(
                "Invalid coordinator event v1 field '{field}' for '{}'",
                self.event_id
            ))
        };
        if self.schema_version != COORDINATOR_EVENT_SCHEMA_VERSION {
            return Err(invalid("schema_version"));
        }
        for (field, value) in [
            ("event_id", &self.event_id),
            ("source", &self.source),
            ("status", &self.status),
        ] {
            if value.is_empty() {
                return Err(invalid(field));
            }
        }
        if self.seq < 0 {
            return Err(invalid("seq"));
        }
        if !matches!(self.ts.as_bytes().get(10), Some(b'T' | b't'))
            || chrono::DateTime::parse_from_rfc3339(&self.ts).is_err()
        {
            return Err(invalid("ts"));
        }
        // An absent payload deserializes as null and is omitted on the wire.
        if !self.payload.is_null() && !self.payload.is_object() {
            return Err(invalid("payload"));
        }
        for key in ["event", "command", "state"] {
            if self.extra.get(key).is_some_and(|value| !value.is_string()) {
                return Err(invalid(key));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn v1_wire_names_are_unique_and_round_trip() {
        for &name in COORDINATOR_EVENT_TYPES_V1 {
            let kind = name.parse::<EventKind>().unwrap();
            assert_eq!(json!(kind), name);
            assert_eq!(kind.as_str(), name);
        }
        for &name in COORDINATOR_EVENT_PHASES_V1 {
            let phase = name.parse::<EventPhase>().unwrap();
            assert_eq!(json!(phase), name);
            assert_eq!(phase.as_str(), name);
        }
        for names in [COORDINATOR_EVENT_TYPES_V1, COORDINATOR_EVENT_PHASES_V1] {
            assert_eq!(
                names.len(),
                names
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
            );
        }
    }

    #[test]
    fn v1_optional_fields_and_invalid_dynamic_inputs() {
        let wire = json!({"schema_version":"1","type":"progress","source":"performer:local",
            "seq":1,"ts":"2026-03-16T00:00:00Z","event_id":"e","status":"running"});
        let record = CoordinatorEventRecord::from_value(wire.clone()).unwrap();
        record.validate_v1().unwrap();
        assert_eq!(record.to_value().unwrap(), wire);
        for (field, bad) in [
            ("type", json!("unknown")),
            ("phase", json!("testing_unknown")),
            ("seq", json!(-1)),
            ("ts", json!("not a timestamp")),
            ("payload", json!([])),
            ("schema_version", json!("2")),
            ("source", json!("")),
            ("status", json!("")),
            ("event_id", json!("")),
            ("command", json!(false)),
        ] {
            let mut input = wire.clone();
            input[field] = bad;
            assert!(
                CoordinatorEventRecord::from_value(input)
                    .unwrap()
                    .validate_v1()
                    .is_err(),
                "{field}"
            );
        }
    }
}
