//! Canonical, provider-agnostic error model for tool runtime errors.
//!
//! MACC shells out to CLI tools (claude, codex, gemini) and receives errors
//! as stderr/stdout text and exit codes — not HTTP response objects. Each
//! provider uses different semantics for the same HTTP status codes:
//!
//! - Claude: 429 = rate-limit, 529 = overload
//! - OpenAI/Codex: 429 = rate-limit OR quota (message-dependent)
//! - Gemini/Vertex: 429 + RESOURCE_EXHAUSTED = quota, overload, or functional limit
//!
//! This module defines the **canonical contract** that all per-adapter
//! normalizers implement and all coordinator consumers use. The MACC core
//! never reasons on raw provider errors — only on [`CanonicalClass`] values.
//!
//! # Error code mapping
//!
//! | CanonicalClass   | E-series | Retryable? | User action? |
//! |------------------|----------|------------|--------------|
//! | Auth             | E201     | No         | Yes          |
//! | ModelUnavailable | E203     | No         | Yes          |
//! | Billing          | E201     | No         | Yes          |
//! | RateLimit        | E601     | Yes        | No           |
//! | QuotaExhausted   | E602     | No         | Yes          |
//! | Overloaded       | E601     | Yes        | No           |
//! | Timeout          | E101     | Yes        | No           |
//! | SessionConflict  | E603     | Yes        | No           |
//! | ToolNotFound     | E102     | No         | Yes          |
//! | OutputMalformed  | E103     | No         | No           |
//! | Network          | E101     | Yes        | No           |
//! | GitConflict      | E304     | Conditional| No           |
//! | PolicyViolation  | E201     | No         | Yes          |
//! | PostCommitFailure| E504     | Conditional| No           |
//! | Internal         | E901     | Yes        | No           |
//! | Unknown          | E901     | No         | No           |

use serde::{Deserialize, Serialize};

// ── Error code constants ────────────────────────────────────────────

/// Session conflict — the tool reported a session ID collision or reuse
/// error. Retryable with a fresh session.
pub const E603_SESSION_CONFLICT: &str = "E603";
/// Performer failed after writing partial work.
/// Retry policy: conditional (safe same-worktree salvage or explicit operator retry).
pub const E104_PERFORMER_PARTIAL_CHANGES: &str = "E104";
/// Performer completed output but exited non-zero.
/// Retry policy: conditional (re-validate completion state before retrying).
pub const E105_PERFORMER_EXIT_NON_ZERO: &str = "E105";
/// Worktree branch conflict during setup/switch.
/// Retry policy: conditional (depends on branch state and conflict resolution).
pub const E304_WORKTREE_BRANCH_CONFLICT: &str = "E304";
/// Worktree checkout command failed.
/// Retry policy: conditional (transient git failure may succeed on retry).
pub const E305_WORKTREE_CHECKOUT_FAILURE: &str = "E305";
/// Worktree reset command failed.
/// Retry policy: conditional (depends on local git index/worktree state).
pub const E306_WORKTREE_RESET_FAILURE: &str = "E306";
/// Coordinator detected conflicting task state mutation.
/// Retry policy: retryable (reconcile + retry can converge).
pub const E403_TASK_STATE_CONFLICT: &str = "E403";
/// Coordinator lease conflict.
pub const E410_COORDINATOR_LEASE_CONFLICT: &str = "E410";
/// Runtime ledger write failed.
pub const E411_RUNTIME_LEDGER_WRITE_FAILED: &str = "E411";
/// Recovery classification failed.
pub const E412_RECOVERY_CLASSIFICATION_FAILED: &str = "E412";
/// Performer heartbeat stale.
pub const E413_PERFORMER_HEARTBEAT_STALE: &str = "E413";
/// Performer process dead.
pub const E414_PERFORMER_PROCESS_DEAD: &str = "E414";
/// Orphaned performer detected.
pub const E415_ORPHANED_PERFORMER_DETECTED: &str = "E415";
/// Force termination failed.
pub const E416_FORCE_TERMINATION_FAILED: &str = "E416";
/// Dirty worktree blocks recovery.
pub const E417_DIRTY_WORKTREE_BLOCKS_RECOVERY: &str = "E417";
/// Stale event rejected.
pub const E418_STALE_EVENT_REJECTED: &str = "E418";
/// Merge was blocked by repository policy (branch rule / gate).
/// Retry policy: not retryable (requires operator or policy change).
pub const E503_MERGE_BLOCKED_BY_POLICY: &str = "E503";
/// Post-merge validation failed after commit/merge step.
/// Retry policy: conditional (depends on validation root cause).
pub const E504_POST_MERGE_VALIDATION_FAILED: &str = "E504";

// ── CanonicalClass ──────────────────────────────────────────────────

/// Provider-agnostic error classification.
///
/// Each adapter normalizer maps its native error patterns to one of these
/// classes. The coordinator runtime only ever switches on `CanonicalClass`,
/// never on raw provider strings or HTTP status codes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub enum CanonicalClass {
    /// Invalid or expired API key / token.
    Auth,
    /// Provider rejected the requested model before generation.
    ModelUnavailable,
    /// Account billing or payment issue.
    Billing,
    /// Transient rate-limit (HTTP 429 or equivalent). Retryable with backoff.
    RateLimit,
    /// Hard quota exhaustion (monthly cap, budget limit). NOT retryable.
    QuotaExhausted,
    /// Provider is overloaded (HTTP 529, 503). Retryable with backoff.
    Overloaded,
    /// Request or connection timeout.
    Timeout,
    /// Session ID collision or reuse error. Retryable with a new session.
    SessionConflict,
    /// Tool CLI binary not found in PATH.
    ToolNotFound,
    /// Tool output could not be parsed / is malformed.
    OutputMalformed,
    /// DNS, TLS, or connection-level failure.
    Network,
    /// Git/worktree branch conflict while preparing or merging a task.
    GitConflict,
    /// Content or safety policy violation.
    PolicyViolation,
    /// Failure surfaced after merge/commit, typically in validation or reconciliation.
    PostCommitFailure,
    /// Provider internal error (HTTP 500).
    Internal,
    /// Cannot classify the error.
    #[default]
    Unknown,
}

impl std::fmt::Display for CanonicalClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self {
            Self::Auth => "auth",
            Self::ModelUnavailable => "model_unavailable",
            Self::Billing => "billing",
            Self::RateLimit => "rate_limit",
            Self::QuotaExhausted => "quota_exhausted",
            Self::Overloaded => "overloaded",
            Self::Timeout => "timeout",
            Self::SessionConflict => "session_conflict",
            Self::ToolNotFound => "tool_not_found",
            Self::OutputMalformed => "output_malformed",
            Self::Network => "network",
            Self::GitConflict => "git_conflict",
            Self::PolicyViolation => "policy_violation",
            Self::PostCommitFailure => "post_commit_failure",
            Self::Internal => "internal",
            Self::Unknown => "unknown",
        };
        f.write_str(label)
    }
}

// ── ToolError ───────────────────────────────────────────────────────

/// A normalized error produced by a per-adapter [`ErrorNormalizer`].
///
/// This is the single error type that flows from adapter normalizers to
/// the coordinator engine and all downstream consumers (TUI, Web, logs).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ToolError {
    /// Which provider produced the error (e.g. `"claude"`, `"codex"`, `"gemini"`).
    pub provider: String,

    /// The canonical classification of this error.
    #[serde(default)]
    pub canonical_class: CanonicalClass,

    /// Whether this error is eligible for automatic retry.
    #[serde(default)]
    pub retryable: bool,

    /// Suggested wait time in seconds before retrying (from `Retry-After`
    /// header or equivalent). `None` when no explicit delay was provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_seconds: Option<u64>,

    /// Whether resolving this error requires human intervention.
    #[serde(default)]
    pub user_action_required: bool,

    /// First 500 characters of the raw error output (for diagnostics).
    #[serde(default)]
    pub raw_message: String,

    /// MACC E-series error code derived from [`canonical_class`].
    #[serde(default)]
    pub error_code: String,

    /// Provider-assigned request identifier (e.g. Claude `req_xxx`), if
    /// extractable from the output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,

    /// Which attempt number produced this error.
    #[serde(default)]
    pub attempt: u32,

    /// The operation that was being performed (e.g. `"performer_run"`,
    /// `"context_gen"`).
    #[serde(default)]
    pub operation: String,
}

// ── ErrorNormalizer trait ────────────────────────────────────────────

/// Trait implemented by each per-adapter error normalizer.
///
/// Each adapter (claude, codex, gemini) provides its own implementation
/// that pattern-matches on stderr/stdout text to produce a canonical
/// [`ToolError`]. The coordinator calls the appropriate normalizer based
/// on the tool ID.
pub trait ErrorNormalizer: Send + Sync {
    /// Adapter-owned shared model quota pool. None retains tool-wide throttling.
    fn quota_scope(&self, _model: &str) -> Option<String> {
        None
    }
    /// Attempt to classify the tool's output into a canonical [`ToolError`].
    ///
    /// Returns `None` if the output does not match any known error pattern,
    /// in which case the caller falls through to generic E101 classification.
    fn normalize(&self, exit_code: i32, stderr: &str, stdout: &str) -> Option<ToolError>;
}

// ── Mapping helpers ─────────────────────────────────────────────────

/// Map a [`CanonicalClass`] to its MACC E-series error code.
pub fn canonical_to_error_code(class: &CanonicalClass) -> &'static str {
    match class {
        CanonicalClass::Auth => "E201",
        CanonicalClass::ModelUnavailable => "E203",
        CanonicalClass::Billing => "E201",
        CanonicalClass::RateLimit => "E601",
        CanonicalClass::QuotaExhausted => "E602",
        CanonicalClass::Overloaded => "E601",
        CanonicalClass::Timeout => "E101",
        CanonicalClass::SessionConflict => E603_SESSION_CONFLICT,
        CanonicalClass::ToolNotFound => "E102",
        CanonicalClass::OutputMalformed => "E103",
        CanonicalClass::Network => "E101",
        CanonicalClass::GitConflict => E304_WORKTREE_BRANCH_CONFLICT,
        CanonicalClass::PolicyViolation => "E201",
        CanonicalClass::PostCommitFailure => E504_POST_MERGE_VALIDATION_FAILED,
        CanonicalClass::Internal => "E901",
        CanonicalClass::Unknown => "E901",
    }
}

/// Retry policy for a concrete E-series error code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryPolicy {
    /// Safe to retry automatically.
    Retryable,
    /// Should not be retried automatically.
    NotRetryable,
    /// May be retried only after additional state/context checks.
    Conditional,
}

/// Map a concrete MACC E-series error code to a canonical class.
///
/// This reverse map is intentionally code-first: granular sub-codes preserve
/// source semantics, while canonical class keeps downstream handling consistent.
pub fn error_code_to_canonical_class(code: &str) -> CanonicalClass {
    match code.trim() {
        "E101" => CanonicalClass::Timeout,
        "E102" => CanonicalClass::ToolNotFound,
        "E103" => CanonicalClass::OutputMalformed,
        E104_PERFORMER_PARTIAL_CHANGES => CanonicalClass::Internal,
        E105_PERFORMER_EXIT_NON_ZERO => CanonicalClass::Internal,
        "E201" => CanonicalClass::Auth,
        "E203" => CanonicalClass::ModelUnavailable,
        "E202" => CanonicalClass::PolicyViolation,
        "E301" => CanonicalClass::Internal,
        "E302" => CanonicalClass::Internal,
        "E303" => CanonicalClass::Internal,
        E304_WORKTREE_BRANCH_CONFLICT => CanonicalClass::GitConflict,
        E305_WORKTREE_CHECKOUT_FAILURE => CanonicalClass::Internal,
        E306_WORKTREE_RESET_FAILURE => CanonicalClass::Internal,
        "E401" => CanonicalClass::Internal,
        "E402" => CanonicalClass::SessionConflict,
        E403_TASK_STATE_CONFLICT => CanonicalClass::SessionConflict,
        "E501" => CanonicalClass::GitConflict,
        "E502" => CanonicalClass::Internal,
        E503_MERGE_BLOCKED_BY_POLICY => CanonicalClass::PolicyViolation,
        E504_POST_MERGE_VALIDATION_FAILED => CanonicalClass::PostCommitFailure,
        "E601" => CanonicalClass::RateLimit,
        "E602" => CanonicalClass::QuotaExhausted,
        E603_SESSION_CONFLICT => CanonicalClass::SessionConflict,
        E410_COORDINATOR_LEASE_CONFLICT => CanonicalClass::SessionConflict,
        E411_RUNTIME_LEDGER_WRITE_FAILED => CanonicalClass::Internal,
        E412_RECOVERY_CLASSIFICATION_FAILED => CanonicalClass::Internal,
        E413_PERFORMER_HEARTBEAT_STALE => CanonicalClass::Internal,
        E414_PERFORMER_PROCESS_DEAD => CanonicalClass::Internal,
        E415_ORPHANED_PERFORMER_DETECTED => CanonicalClass::Internal,
        E416_FORCE_TERMINATION_FAILED => CanonicalClass::Internal,
        E417_DIRTY_WORKTREE_BLOCKS_RECOVERY => CanonicalClass::GitConflict,
        E418_STALE_EVENT_REJECTED => CanonicalClass::SessionConflict,
        "E901" => CanonicalClass::Unknown,
        _ => CanonicalClass::Unknown,
    }
}

/// Return retry policy guidance for MACC E-series codes.
pub fn retry_policy_for_error_code(code: &str) -> RetryPolicy {
    match code.trim() {
        "E101" | "E601" | E603_SESSION_CONFLICT | E403_TASK_STATE_CONFLICT => {
            RetryPolicy::Retryable
        }
        "E102"
        | "E103"
        | "E201"
        | "E202"
        | "E203"
        | E503_MERGE_BLOCKED_BY_POLICY
        | "E602"
        | "E901"
        | E410_COORDINATOR_LEASE_CONFLICT
        | E411_RUNTIME_LEDGER_WRITE_FAILED
        | E412_RECOVERY_CLASSIFICATION_FAILED
        | E415_ORPHANED_PERFORMER_DETECTED
        | E416_FORCE_TERMINATION_FAILED
        | E417_DIRTY_WORKTREE_BLOCKS_RECOVERY
        | E418_STALE_EVENT_REJECTED => RetryPolicy::NotRetryable,
        E104_PERFORMER_PARTIAL_CHANGES
        | E105_PERFORMER_EXIT_NON_ZERO
        | "E301"
        | "E302"
        | "E303"
        | E304_WORKTREE_BRANCH_CONFLICT
        | E305_WORKTREE_CHECKOUT_FAILURE
        | E306_WORKTREE_RESET_FAILURE
        | "E401"
        | "E402"
        | "E501"
        | "E502"
        | E504_POST_MERGE_VALIDATION_FAILED
        | E413_PERFORMER_HEARTBEAT_STALE
        | E414_PERFORMER_PROCESS_DEAD => RetryPolicy::Conditional,
        _ => RetryPolicy::NotRetryable,
    }
}

/// Returns `true` if the given [`CanonicalClass`] is eligible for automatic
/// retry by default.
pub fn is_retryable(class: &CanonicalClass) -> bool {
    matches!(
        class,
        CanonicalClass::RateLimit
            | CanonicalClass::Overloaded
            | CanonicalClass::Timeout
            | CanonicalClass::SessionConflict
            | CanonicalClass::Network
            | CanonicalClass::Internal
    )
}

/// Returns `true` if the given [`CanonicalClass`] requires human
/// intervention to resolve (e.g. fixing an API key, topping up billing).
pub fn is_user_action_required(class: &CanonicalClass) -> bool {
    matches!(
        class,
        CanonicalClass::Auth
            | CanonicalClass::ModelUnavailable
            | CanonicalClass::Billing
            | CanonicalClass::QuotaExhausted
            | CanonicalClass::PolicyViolation
            | CanonicalClass::ToolNotFound
    )
}

/// Truncate a raw error message to at most 500 characters for storage.
pub fn truncate_raw_message(msg: &str) -> String {
    if msg.len() <= 500 {
        msg.to_string()
    } else {
        // Cut on a character boundary: tool output is often non-ASCII.
        let mut end = 500;
        while !msg.is_char_boundary(end) {
            end -= 1;
        }
        let mut s = msg[..end].to_string();
        s.push('…');
        s
    }
}

// ── NormalizerRegistration & NormalizerRegistry ──────────────────────

/// Registration entry for a per-adapter error normalizer.
///
/// Each adapter crate submits one via `inventory::submit!` at link time.
/// The coordinator builds a [`NormalizerRegistry`] from all submitted
/// entries at startup via [`NormalizerRegistry::from_inventory`].
pub struct NormalizerRegistration {
    /// Tool identifier this normalizer handles (e.g. `"claude"`).
    pub tool_id: &'static str,
    /// Factory that constructs a fresh normalizer instance on each call.
    pub factory: fn() -> Box<dyn ErrorNormalizer>,
}

inventory::collect!(NormalizerRegistration);

/// Maps tool identifiers to their per-adapter error normalizers.
///
/// Built at coordinator startup from all [`NormalizerRegistration`] entries
/// submitted by adapter crates. The coordinator passes a reference to this
/// registry through the job-completion path so that `macc-core` itself
/// contains no tool-specific logic.
pub struct NormalizerRegistry {
    entries: std::collections::HashMap<String, fn() -> Box<dyn ErrorNormalizer>>,
}

impl NormalizerRegistry {
    /// Build from all `NormalizerRegistration` entries collected by
    /// `inventory`. Adapter crates must be linked into the binary for their
    /// registrations to appear.
    pub fn from_inventory() -> Self {
        let entries = inventory::iter::<NormalizerRegistration>
            .into_iter()
            .map(|r| (r.tool_id.to_string(), r.factory))
            .collect();
        Self { entries }
    }

    /// Empty registry — no normalizers registered.
    ///
    /// Useful in tests or contexts where no adapter crates are linked.
    pub fn empty() -> Self {
        Self {
            entries: std::collections::HashMap::new(),
        }
    }

    /// Instantiate the normalizer for `tool_id`, or `None` if unregistered.
    pub fn get(&self, tool_id: &str) -> Option<Box<dyn ErrorNormalizer>> {
        self.entries.get(tool_id).map(|f| f())
    }
}

// ── Unit tests ──────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_to_error_code_mapping() {
        assert_eq!(canonical_to_error_code(&CanonicalClass::Auth), "E201");
        assert_eq!(canonical_to_error_code(&CanonicalClass::Billing), "E201");
        assert_eq!(canonical_to_error_code(&CanonicalClass::RateLimit), "E601");
        assert_eq!(
            canonical_to_error_code(&CanonicalClass::QuotaExhausted),
            "E602"
        );
        assert_eq!(canonical_to_error_code(&CanonicalClass::Overloaded), "E601");
        assert_eq!(canonical_to_error_code(&CanonicalClass::Timeout), "E101");
        assert_eq!(
            canonical_to_error_code(&CanonicalClass::SessionConflict),
            "E603"
        );
        assert_eq!(
            canonical_to_error_code(&CanonicalClass::ToolNotFound),
            "E102"
        );
        assert_eq!(
            canonical_to_error_code(&CanonicalClass::OutputMalformed),
            "E103"
        );
        assert_eq!(canonical_to_error_code(&CanonicalClass::Network), "E101");
        assert_eq!(
            canonical_to_error_code(&CanonicalClass::GitConflict),
            E304_WORKTREE_BRANCH_CONFLICT
        );
        assert_eq!(
            canonical_to_error_code(&CanonicalClass::PolicyViolation),
            "E201"
        );
        assert_eq!(
            canonical_to_error_code(&CanonicalClass::PostCommitFailure),
            E504_POST_MERGE_VALIDATION_FAILED
        );
        assert_eq!(canonical_to_error_code(&CanonicalClass::Internal), "E901");
        assert_eq!(canonical_to_error_code(&CanonicalClass::Unknown), "E901");
    }

    #[test]
    fn retryable_classification() {
        // Retryable
        assert!(is_retryable(&CanonicalClass::RateLimit));
        assert!(is_retryable(&CanonicalClass::Overloaded));
        assert!(is_retryable(&CanonicalClass::Timeout));
        assert!(is_retryable(&CanonicalClass::SessionConflict));
        assert!(is_retryable(&CanonicalClass::Network));
        assert!(is_retryable(&CanonicalClass::Internal));

        // Not retryable
        assert!(!is_retryable(&CanonicalClass::Auth));
        assert!(!is_retryable(&CanonicalClass::Billing));
        assert!(!is_retryable(&CanonicalClass::QuotaExhausted));
        assert!(!is_retryable(&CanonicalClass::ToolNotFound));
        assert!(!is_retryable(&CanonicalClass::OutputMalformed));
        assert!(!is_retryable(&CanonicalClass::GitConflict));
        assert!(!is_retryable(&CanonicalClass::PolicyViolation));
        assert!(!is_retryable(&CanonicalClass::PostCommitFailure));
        assert!(!is_retryable(&CanonicalClass::Unknown));
    }

    #[test]
    fn user_action_required_classification() {
        // Requires user action
        assert!(is_user_action_required(&CanonicalClass::Auth));
        assert!(is_user_action_required(&CanonicalClass::Billing));
        assert!(is_user_action_required(&CanonicalClass::QuotaExhausted));
        assert!(is_user_action_required(&CanonicalClass::PolicyViolation));
        assert!(is_user_action_required(&CanonicalClass::ToolNotFound));

        // Does not require user action
        assert!(!is_user_action_required(&CanonicalClass::RateLimit));
        assert!(!is_user_action_required(&CanonicalClass::Overloaded));
        assert!(!is_user_action_required(&CanonicalClass::Timeout));
        assert!(!is_user_action_required(&CanonicalClass::SessionConflict));
        assert!(!is_user_action_required(&CanonicalClass::Network));
        assert!(!is_user_action_required(&CanonicalClass::GitConflict));
        assert!(!is_user_action_required(&CanonicalClass::Internal));
        assert!(!is_user_action_required(&CanonicalClass::PostCommitFailure));
        assert!(!is_user_action_required(&CanonicalClass::Unknown));
        assert!(!is_user_action_required(&CanonicalClass::OutputMalformed));
    }

    #[test]
    fn tool_error_serialization_roundtrip() {
        let err = ToolError {
            provider: "claude".into(),
            canonical_class: CanonicalClass::Overloaded,
            retryable: true,
            retry_after_seconds: Some(30),
            user_action_required: false,
            raw_message: "API Error: 529 overloaded".into(),
            error_code: "E601".into(),
            request_id: Some("req_011CZ9GZzDNEuAo5ALcxo3UK".into()),
            attempt: 1,
            operation: "performer_run".into(),
        };

        let json = serde_json::to_string(&err).expect("serialize");
        let back: ToolError = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(err, back);
    }

    #[test]
    fn tool_error_default() {
        let err = ToolError::default();
        assert_eq!(err.provider, "");
        assert_eq!(err.canonical_class, CanonicalClass::Unknown);
        assert!(!err.retryable);
        assert_eq!(err.retry_after_seconds, None);
        assert!(!err.user_action_required);
        assert_eq!(err.raw_message, "");
        assert_eq!(err.error_code, "");
        assert_eq!(err.request_id, None);
        assert_eq!(err.attempt, 0);
        assert_eq!(err.operation, "");
    }

    #[test]
    fn tool_error_skip_serializing_none_fields() {
        let err = ToolError {
            provider: "codex".into(),
            canonical_class: CanonicalClass::RateLimit,
            retryable: true,
            retry_after_seconds: None,
            user_action_required: false,
            raw_message: "429 Too Many Requests".into(),
            error_code: "E601".into(),
            request_id: None,
            attempt: 2,
            operation: "performer_run".into(),
        };

        let json = serde_json::to_string(&err).expect("serialize");
        assert!(!json.contains("retry_after_seconds"));
        assert!(!json.contains("request_id"));

        let back: ToolError = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(err, back);
    }

    #[test]
    fn canonical_class_default_is_unknown() {
        assert_eq!(CanonicalClass::default(), CanonicalClass::Unknown);
    }

    #[test]
    fn canonical_class_display() {
        assert_eq!(CanonicalClass::Auth.to_string(), "auth");
        assert_eq!(CanonicalClass::RateLimit.to_string(), "rate_limit");
        assert_eq!(
            CanonicalClass::QuotaExhausted.to_string(),
            "quota_exhausted"
        );
        assert_eq!(CanonicalClass::Overloaded.to_string(), "overloaded");
        assert_eq!(
            CanonicalClass::SessionConflict.to_string(),
            "session_conflict"
        );
        assert_eq!(CanonicalClass::GitConflict.to_string(), "git_conflict");
        assert_eq!(
            CanonicalClass::PostCommitFailure.to_string(),
            "post_commit_failure"
        );
        assert_eq!(CanonicalClass::Unknown.to_string(), "unknown");
    }

    #[test]
    fn truncate_raw_message_short() {
        let msg = "short error";
        assert_eq!(truncate_raw_message(msg), "short error");
    }

    #[test]
    fn truncate_raw_message_cuts_on_a_character_boundary() {
        let msg = format!("{}é{}", "a".repeat(499), "b".repeat(20));
        let truncated = truncate_raw_message(&msg);
        assert!(truncated.ends_with('…'));
        assert!(truncated.starts_with(&"a".repeat(499)));
    }

    #[test]
    fn truncate_raw_message_long() {
        let msg = "x".repeat(600);
        let truncated = truncate_raw_message(&msg);
        assert_eq!(truncated.len(), 503); // 500 + "…" (3 bytes UTF-8)
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn error_code_constants() {
        assert_eq!(E104_PERFORMER_PARTIAL_CHANGES, "E104");
        assert_eq!(E105_PERFORMER_EXIT_NON_ZERO, "E105");
        assert_eq!(E304_WORKTREE_BRANCH_CONFLICT, "E304");
        assert_eq!(E305_WORKTREE_CHECKOUT_FAILURE, "E305");
        assert_eq!(E306_WORKTREE_RESET_FAILURE, "E306");
        assert_eq!(E403_TASK_STATE_CONFLICT, "E403");
        assert_eq!(E503_MERGE_BLOCKED_BY_POLICY, "E503");
        assert_eq!(E504_POST_MERGE_VALIDATION_FAILED, "E504");
        assert_eq!(E603_SESSION_CONFLICT, "E603");
        assert_eq!(E410_COORDINATOR_LEASE_CONFLICT, "E410");
        assert_eq!(E411_RUNTIME_LEDGER_WRITE_FAILED, "E411");
        assert_eq!(E412_RECOVERY_CLASSIFICATION_FAILED, "E412");
        assert_eq!(E413_PERFORMER_HEARTBEAT_STALE, "E413");
        assert_eq!(E414_PERFORMER_PROCESS_DEAD, "E414");
        assert_eq!(E415_ORPHANED_PERFORMER_DETECTED, "E415");
        assert_eq!(E416_FORCE_TERMINATION_FAILED, "E416");
        assert_eq!(E417_DIRTY_WORKTREE_BLOCKS_RECOVERY, "E417");
        assert_eq!(E418_STALE_EVENT_REJECTED, "E418");
    }

    #[test]
    fn new_subcodes_map_to_expected_canonical_class() {
        assert_eq!(
            error_code_to_canonical_class(E104_PERFORMER_PARTIAL_CHANGES),
            CanonicalClass::Internal
        );
        assert_eq!(
            error_code_to_canonical_class(E105_PERFORMER_EXIT_NON_ZERO),
            CanonicalClass::Internal
        );
        assert_eq!(
            error_code_to_canonical_class(E304_WORKTREE_BRANCH_CONFLICT),
            CanonicalClass::GitConflict
        );
        assert_eq!(
            error_code_to_canonical_class(E305_WORKTREE_CHECKOUT_FAILURE),
            CanonicalClass::Internal
        );
        assert_eq!(
            error_code_to_canonical_class(E306_WORKTREE_RESET_FAILURE),
            CanonicalClass::Internal
        );
        assert_eq!(
            error_code_to_canonical_class(E403_TASK_STATE_CONFLICT),
            CanonicalClass::SessionConflict
        );
        assert_eq!(
            error_code_to_canonical_class(E503_MERGE_BLOCKED_BY_POLICY),
            CanonicalClass::PolicyViolation
        );
        assert_eq!(
            error_code_to_canonical_class(E504_POST_MERGE_VALIDATION_FAILED),
            CanonicalClass::PostCommitFailure
        );
        assert_eq!(
            error_code_to_canonical_class(E410_COORDINATOR_LEASE_CONFLICT),
            CanonicalClass::SessionConflict
        );
        assert_eq!(
            error_code_to_canonical_class(E411_RUNTIME_LEDGER_WRITE_FAILED),
            CanonicalClass::Internal
        );
        assert_eq!(
            error_code_to_canonical_class(E412_RECOVERY_CLASSIFICATION_FAILED),
            CanonicalClass::Internal
        );
        assert_eq!(
            error_code_to_canonical_class(E413_PERFORMER_HEARTBEAT_STALE),
            CanonicalClass::Internal
        );
        assert_eq!(
            error_code_to_canonical_class(E414_PERFORMER_PROCESS_DEAD),
            CanonicalClass::Internal
        );
        assert_eq!(
            error_code_to_canonical_class(E415_ORPHANED_PERFORMER_DETECTED),
            CanonicalClass::Internal
        );
        assert_eq!(
            error_code_to_canonical_class(E416_FORCE_TERMINATION_FAILED),
            CanonicalClass::Internal
        );
        assert_eq!(
            error_code_to_canonical_class(E417_DIRTY_WORKTREE_BLOCKS_RECOVERY),
            CanonicalClass::GitConflict
        );
        assert_eq!(
            error_code_to_canonical_class(E418_STALE_EVENT_REJECTED),
            CanonicalClass::SessionConflict
        );
    }

    #[test]
    fn new_subcodes_retry_policy() {
        assert_eq!(
            retry_policy_for_error_code(E104_PERFORMER_PARTIAL_CHANGES),
            RetryPolicy::Conditional
        );
        assert_eq!(
            retry_policy_for_error_code(E105_PERFORMER_EXIT_NON_ZERO),
            RetryPolicy::Conditional
        );
        assert_eq!(
            retry_policy_for_error_code(E304_WORKTREE_BRANCH_CONFLICT),
            RetryPolicy::Conditional
        );
        assert_eq!(
            retry_policy_for_error_code(E305_WORKTREE_CHECKOUT_FAILURE),
            RetryPolicy::Conditional
        );
        assert_eq!(
            retry_policy_for_error_code(E306_WORKTREE_RESET_FAILURE),
            RetryPolicy::Conditional
        );
        assert_eq!(
            retry_policy_for_error_code(E403_TASK_STATE_CONFLICT),
            RetryPolicy::Retryable
        );
        assert_eq!(
            retry_policy_for_error_code(E503_MERGE_BLOCKED_BY_POLICY),
            RetryPolicy::NotRetryable
        );
        assert_eq!(
            retry_policy_for_error_code(E504_POST_MERGE_VALIDATION_FAILED),
            RetryPolicy::Conditional
        );
        assert_eq!(
            retry_policy_for_error_code(E410_COORDINATOR_LEASE_CONFLICT),
            RetryPolicy::NotRetryable
        );
        assert_eq!(
            retry_policy_for_error_code(E411_RUNTIME_LEDGER_WRITE_FAILED),
            RetryPolicy::NotRetryable
        );
        assert_eq!(
            retry_policy_for_error_code(E412_RECOVERY_CLASSIFICATION_FAILED),
            RetryPolicy::NotRetryable
        );
        assert_eq!(
            retry_policy_for_error_code(E413_PERFORMER_HEARTBEAT_STALE),
            RetryPolicy::Conditional
        );
        assert_eq!(
            retry_policy_for_error_code(E414_PERFORMER_PROCESS_DEAD),
            RetryPolicy::Conditional
        );
        assert_eq!(
            retry_policy_for_error_code(E415_ORPHANED_PERFORMER_DETECTED),
            RetryPolicy::NotRetryable
        );
        assert_eq!(
            retry_policy_for_error_code(E416_FORCE_TERMINATION_FAILED),
            RetryPolicy::NotRetryable
        );
        assert_eq!(
            retry_policy_for_error_code(E417_DIRTY_WORKTREE_BLOCKS_RECOVERY),
            RetryPolicy::NotRetryable
        );
        assert_eq!(
            retry_policy_for_error_code(E418_STALE_EVENT_REJECTED),
            RetryPolicy::NotRetryable
        );
    }

    #[test]
    fn retryable_and_error_code_consistency() {
        // Verify that retryable classes map to error codes that should be
        // in the default retry list.
        let retryable_classes = [
            CanonicalClass::RateLimit,
            CanonicalClass::Overloaded,
            CanonicalClass::Timeout,
            CanonicalClass::SessionConflict,
            CanonicalClass::Network,
            CanonicalClass::Internal,
        ];
        for class in &retryable_classes {
            assert!(is_retryable(class), "{class} should be retryable");
        }

        // Non-retryable classes that require user action should not be retried
        let non_retryable_user = [
            CanonicalClass::Auth,
            CanonicalClass::Billing,
            CanonicalClass::QuotaExhausted,
            CanonicalClass::PolicyViolation,
        ];
        for class in &non_retryable_user {
            assert!(!is_retryable(class), "{class} should NOT be retryable");
            assert!(
                is_user_action_required(class),
                "{class} should require user action"
            );
        }
    }
}
