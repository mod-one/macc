#[derive(Debug, Clone, Default)]
pub struct CoordinatorEnvConfig {
    pub prd: Option<String>,
    pub coordinator_tool: Option<String>,
    pub reference_branch: Option<String>,
    pub tool_priority: Option<String>,
    pub max_parallel_per_tool_json: Option<String>,
    pub tool_specializations_json: Option<String>,
    pub max_dispatch: Option<usize>,
    pub max_parallel: Option<usize>,
    pub timeout_seconds: Option<usize>,
    pub phase_runner_max_attempts: Option<usize>,
    pub log_flush_lines: Option<usize>,
    pub log_flush_ms: Option<u64>,
    pub mirror_json_debounce_ms: Option<u64>,
    pub stale_claimed_seconds: Option<usize>,
    pub stale_in_progress_seconds: Option<usize>,
    pub stale_changes_requested_seconds: Option<usize>,
    pub stale_action: Option<String>,
    pub storage_mode: Option<String>,
    pub merge_ai_fix: Option<bool>,
    pub merge_job_timeout_seconds: Option<usize>,
    pub merge_hook_timeout_seconds: Option<u64>,
    pub ghost_heartbeat_grace_seconds: Option<i64>,
    pub dispatch_cooldown_seconds: Option<u64>,
    pub json_compat: Option<bool>,
    pub legacy_json_fallback: Option<bool>,
    pub error_code_retry_list: Option<String>,
    pub error_code_retry_max: Option<usize>,
    pub cutover_gate_window_events: Option<usize>,
    pub cutover_gate_max_blocked_ratio: Option<f64>,
    pub cutover_gate_max_stale_ratio: Option<f64>,
    pub rate_limit_backoff_base_seconds: Option<u64>,
    pub rate_limit_backoff_max_seconds: Option<u64>,
    pub rate_limit_fallback_enabled: Option<bool>,
    pub rate_limit_throttle_parallel: Option<bool>,
    pub force_kill_grace_seconds: Option<u64>,
    pub max_review_cycles: Option<usize>,
    pub safety_policy: Option<String>,
    pub destructive_actions: Option<String>,
    pub disable_testing: Option<bool>,
    pub disable_review: Option<bool>,
    pub testing_mode: Option<String>,
    pub review_mode: Option<String>,
}

impl CoordinatorEnvConfig {
    /// An explicit run override replaces the entire map, including zero limits.
    pub(crate) fn tool_limits(
        &self,
        cfg: &crate::config::CoordinatorConfigResolved,
    ) -> std::collections::HashMap<String, usize> {
        self.max_parallel_per_tool_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_else(|| cfg.max_parallel_per_tool.clone().into_iter().collect())
    }

    /// Use the same delivery branch for history, startup recovery and dispatch.
    pub fn delivery_branch<'a>(
        &'a self,
        cfg: Option<&'a crate::config::CoordinatorConfig>,
    ) -> &'a str {
        self.reference_branch
            .as_deref()
            .or_else(|| cfg.and_then(|c| c.reference_branch.as_deref()))
            .unwrap_or("main")
    }
}
