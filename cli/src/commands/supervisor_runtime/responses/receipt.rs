//! A persisted prompt is not proof that the provider process ever started.
use super::*;

pub(super) fn invoked(dir: &Path, prompt: &str) -> Result<bool> {
    if optional_bytes(&dir.join("response-prompt.txt"))?.as_deref() != Some(prompt.as_bytes()) {
        return Ok(false);
    }
    let Some(raw) = optional_bytes(&dir.join("agent-status.json"))? else {
        return Ok(false);
    };
    let status: serde_json::Value = serde_json::from_slice(&raw).map_err(|e| {
        MaccError::Validation(format!("Invalid supervisor invocation receipt: {e}"))
    })?;
    Ok(status["phase"] == "response"
        && status["pid"].as_u64().is_some_and(|pid| pid > 0)
        && status["spawned_at"].as_str().is_some()
        && status["prompt_delivered_at"].as_str().is_some()
        && matches!(
            status["state"].as_str(),
            Some("prompt_delivered" | "running" | "exited" | "failed" | "timed_out")
        ))
}
