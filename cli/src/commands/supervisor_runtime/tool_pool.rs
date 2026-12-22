//! Pick an available supervisor tool and share the coordinator's quota cooldowns.
//!
//! A supervisor whose own tool hit its usage limit must not escalate the
//! incident it was asked to handle: it uses the next enabled tool, or reports
//! that no tool is available and when the earliest one is back.
use super::tool::Agent;
use macc_core::config::{CanonicalConfig, CoordinatorConfigResolved};
use macc_core::coordinator::error_normalizer::{NormalizerRegistry, ToolError};
use macc_core::coordinator::{quota_scope, rate_limit};
use macc_core::coordinator_storage::{CoordinatorStoragePaths, SqliteStorage};
use macc_core::supervisor::SupervisorConfig;
use macc_core::{MaccError, ProjectPaths, Result};
use std::path::Path;

/// Status of an intervention waiting for a supervisor tool.
pub const WAITING_TOOL: &str = "waiting_tool";

/// Throttle key shared with the coordinator (account/pool scope when known).
pub fn key(tool: &str, model: &str) -> String {
    NormalizerRegistry::from_inventory()
        .get(tool)
        .and_then(|n| n.quota_scope(model))
        .map(|scope| format!("{tool}::{scope}"))
        .unwrap_or_else(|| tool.to_string())
}

fn throttles(paths: &ProjectPaths) -> Result<rate_limit::ToolThrottleRegistry> {
    let storage = CoordinatorStoragePaths::from_project_paths(paths);
    if !storage.sqlite_path.exists() {
        return Ok(Default::default());
    }
    SqliteStorage::new(storage).load_throttle_registry()
}

/// When `agent` is usable again (unix seconds), or `None` when it is usable now.
fn blocked_until(
    registry: &rate_limit::ToolThrottleRegistry,
    agent: &Agent,
    now: i64,
) -> Option<u64> {
    let key = key(&agent.id, &agent.model);
    let stamp = chrono::DateTime::from_timestamp(now, 0)
        .unwrap_or_default()
        .to_rfc3339();
    if quota_scope::available(registry, &key, &agent.id, &stamp) {
        return None;
    }
    Some(quota_scope::until(registry, &key, &agent.id).max(now.max(0) as u64 + 60))
}

/// The agent is not cooling down.
#[cfg(test)]
pub fn available(paths: &ProjectPaths, agent: &Agent) -> Result<bool> {
    Ok(blocked_until(&throttles(paths)?, agent, chrono::Utc::now().timestamp()).is_none())
}

pub enum Selection {
    Available(Box<Agent>),
    /// Every candidate is cooling down: `(tool, available again at)` and the earliest time.
    Unavailable {
        tools: Vec<(String, u64)>,
        until: u64,
    },
}

impl Selection {
    pub fn message(&self) -> Option<String> {
        let Selection::Unavailable { tools, until } = self else {
            return None;
        };
        Some(format!(
            "No supervisor tool available: {}. The supervisor waits and retries at {}; nothing was escalated.",
            tools
                .iter()
                .map(|(tool, at)| format!("{tool} (usage limit until {})", stamp(*at)))
                .collect::<Vec<_>>()
                .join(", "),
            stamp(*until)
        ))
    }
}

pub fn stamp(unix: u64) -> String {
    chrono::DateTime::from_timestamp(unix as i64, 0)
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| unix.to_string())
}

/// The first configured tool that is not cooling down.
pub fn select(
    paths: &ProjectPaths,
    canonical: &CanonicalConfig,
    config: &SupervisorConfig,
) -> Result<Selection> {
    let registry = throttles(paths)?;
    let now = chrono::Utc::now().timestamp();
    let mut waiting = Vec::new();
    let mut last_error = None;
    for id in Agent::candidates(canonical, config) {
        let agent = match Agent::resolve_as(&paths.root, canonical, config, &id) {
            Ok(agent) => agent,
            // A tool without a usable performer is not a fallback.
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        match blocked_until(&registry, &agent, now) {
            None => match agent.verify() {
                Ok(_) => return Ok(Selection::Available(Box::new(agent))),
                Err(error) => {
                    tracing::warn!(tool=%id, %error, "Supervisor tool failed readiness check");
                    last_error.get_or_insert(error);
                }
            },
            Some(until) => waiting.push((agent.id.clone(), until)),
        }
    }
    match waiting.iter().map(|(_, until)| *until).min() {
        Some(until) => Ok(Selection::Unavailable {
            tools: waiting,
            until,
        }),
        None => Err(last_error.unwrap_or_else(|| {
            MaccError::Validation("Supervisor requires an enabled AI tool".into())
        })),
    }
}

/// Record a usage-limit/rate-limit failure written by the tool runner in
/// `dir/tool-error.json` as a cooldown shared with the coordinator. Returns
/// when the tool is usable again, or `None` when the failure was not a quota.
pub fn record_failure(
    paths: &ProjectPaths,
    canonical: &CanonicalConfig,
    tool: &str,
    model: &str,
    dir: &Path,
) -> Result<Option<u64>> {
    let Ok(bytes) = std::fs::read(dir.join("tool-error.json")) else {
        return Ok(None);
    };
    let error: ToolError = serde_json::from_slice(&bytes)
        .map_err(|e| MaccError::Validation(format!("Invalid normalized tool error: {e}")))?;
    if !matches!(error.error_code.as_str(), "E601" | "E602") {
        return Ok(None);
    }
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(paths));
    let key = key(tool, model);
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
            source_header: Some("supervisor".into()),
        },
        delay,
        now,
    );
    let until = entry.throttled_until.max(now + delay);
    db.upsert_tool_throttle(&key, &entry)?;
    Ok(Some(until))
}

const WAIT_FILE: &str = "tool-unavailable.json";

/// Persist when an intervention waiting for a tool may run again.
pub fn record_wait(dir: &Path, until: u64) -> Result<()> {
    super::report::write_json(&dir.join(WAIT_FILE), &serde_json::json!({ "until": until }))
}

pub fn recorded_wait(dir: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(dir.join(WAIT_FILE)).ok()?;
    serde_json::from_str::<serde_json::Value>(&text).ok()?["until"].as_u64()
}

/// An intervention failed because its tool hit a usage limit: record the
/// cooldown and turn the failure into a wait (with a fallback tool when one
/// is available now) instead of an escalation. Returns the wait message.
pub fn absorb_quota_failure(
    paths: &ProjectPaths,
    canonical: &CanonicalConfig,
    config: &SupervisorConfig,
    tool: &str,
    model: &str,
    dir: &Path,
) -> Result<Option<String>> {
    let Some(back) = record_failure(paths, canonical, tool, model, dir)? else {
        return Ok(None);
    };
    let (until, next) = match select(paths, canonical, config)? {
        Selection::Available(agent) => (
            chrono::Utc::now().timestamp().max(0) as u64,
            format!("The supervisor retries now with {}.", agent.id),
        ),
        unavailable @ Selection::Unavailable { until, .. } => {
            (until, unavailable.message().unwrap_or_default())
        }
    };
    record_wait(dir, until)?;
    Ok(Some(format!(
        "Supervisor tool {tool} hit its usage limit (back at {}). {next}",
        stamp(back)
    )))
}

#[cfg(test)]
#[path = "tool_pool_tests.rs"]
mod tests;
