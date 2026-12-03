//! Share the coordinator's account/pool cooldowns without replacing its registry.
use super::*;
use macc_core::{
    config::CoordinatorConfigResolved,
    coordinator::{
        error_normalizer::{NormalizerRegistry, ToolError},
        quota_scope, rate_limit,
    },
    coordinator_storage::{CoordinatorStoragePaths, SqliteStorage},
};

fn key(agent: &Agent) -> String {
    NormalizerRegistry::from_inventory()
        .get(&agent.id)
        .and_then(|n| n.quota_scope(&agent.model))
        .map(|scope| format!("{}::{scope}", agent.id))
        .unwrap_or_else(|| agent.id.clone())
}

pub(super) fn available(paths: &ProjectPaths, agent: &Agent) -> Result<bool> {
    let storage = CoordinatorStoragePaths::from_project_paths(paths);
    if !storage.sqlite_path.exists() {
        return Ok(true);
    }
    let registry = SqliteStorage::new(storage).load_throttle_registry()?;
    Ok(quota_scope::available(
        &registry,
        &key(agent),
        &agent.id,
        &chrono::Utc::now().to_rfc3339(),
    ))
}

pub(super) fn record_failure(
    paths: &ProjectPaths,
    canonical: &CanonicalConfig,
    agent: &Agent,
    dir: &Path,
) -> Result<bool> {
    let path = dir.join("tool-error.json");
    let Some(bytes) = optional_bytes(&path)? else {
        return Ok(false);
    };
    let error: ToolError = serde_json::from_slice(&bytes).map_err(|e| {
        MaccError::Validation(format!("Invalid normalized response tool error: {e}"))
    })?;
    if !matches!(error.error_code.as_str(), "E601" | "E602") {
        return Ok(false);
    }
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(paths));
    let key = key(agent);
    let mut entry = db
        .load_throttle_registry()?
        .remove(&key)
        .unwrap_or_else(|| rate_limit::ToolThrottleState {
            tool_id: key.clone(),
            ..Default::default()
        });
    let settings = CoordinatorConfigResolved::resolve(canonical.automation.coordinator.as_ref());
    let now = chrono::Utc::now().timestamp().max(0) as u64;
    let delay = if error.error_code == "E602" {
        // Same missing-reset fallback as the coordinator's native quota retry.
        error.retry_after_seconds.unwrap_or(3600)
    } else {
        rate_limit::compute_backoff_delay(
            (entry.consecutive_429_count as usize).saturating_add(1),
            settings.rate_limit_backoff_base_seconds,
            settings.rate_limit_backoff_max_seconds,
            error.retry_after_seconds,
        )
    }
    .max(entry.throttled_until.saturating_sub(now));
    rate_limit::update_throttle_state(
        &mut entry,
        &rate_limit::RateLimitInfo {
            tool_id: key.clone(),
            error_code: error.error_code,
            retry_after_seconds: error.retry_after_seconds,
            detected_at: now,
            source_header: Some("supervisor_response".into()),
        },
        delay,
        now,
    );
    db.upsert_tool_throttle(&key, &entry)?;
    Ok(true)
}
