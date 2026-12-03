//! Finite typed configuration changes; governance and secret fields are excluded.
use super::*;
use crate::config::CanonicalConfig;

pub(super) fn configured(
    mut config: CanonicalConfig,
    effect: &ConfigurationEffect,
) -> crate::Result<CanonicalConfig> {
    if effect.expected_revision.is_empty() || effect.changes.is_empty() {
        return Err(error(
            "Configuration requires a revision and explicit changes",
        ));
    }
    for (pointer, replacement) in &effect.changes {
        let invalid = || error(format!("Unsafe or invalid configuration effect: {pointer}"));
        let text = || {
            replacement
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(invalid)
        };
        let segments: Vec<_> = pointer.split('/').collect();
        match segments.as_slice() {
            ["", "automation", "coordinator", "coordinator_tool"] => {
                config
                    .automation
                    .coordinator
                    .get_or_insert_with(Default::default)
                    .coordinator_tool = Some(text()?.into());
            }
            ["", "automation", "coordinator", key @ ("max_parallel" | "max_dispatch")] => {
                let count = replacement
                    .as_u64()
                    .filter(|n| *n > 0)
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(invalid)?;
                let coordinator = config
                    .automation
                    .coordinator
                    .get_or_insert_with(Default::default);
                if *key == "max_parallel" {
                    coordinator.max_parallel = Some(count);
                } else {
                    coordinator.max_dispatch = Some(count);
                }
            }
            ["", "tools", "config", tool, key @ ("model" | "model_reasoning_effort" | "effort")]
                if !tool.is_empty()
                    && tool
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') =>
            {
                text()?;
                config
                    .tools
                    .config
                    .entry((*tool).into())
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .ok_or_else(invalid)?
                    .insert((*key).into(), replacement.clone());
            }
            _ => return Err(invalid()),
        }
    }
    config.validate()?;
    Ok(config)
}
