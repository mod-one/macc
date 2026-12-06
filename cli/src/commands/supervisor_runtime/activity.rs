//! Heartbeats describe an AI subprocess without claiming repair progress or success.
use super::report::write_json;
use macc_core::{supervisor::SupervisorConfig, Result};
use serde_json::{json, Value};
use std::path::Path;

pub(super) fn record(
    root: &Path,
    config: &SupervisorConfig,
    dir: &Path,
    phase: &str,
    pid: Option<u32>,
    elapsed: u64,
    state: &str,
) -> Result<()> {
    let bytes = |stream: &str| {
        std::fs::metadata(dir.join(format!("{phase}-{stream}.log")))
            .map(|m| m.len())
            .unwrap_or(0)
    };
    let stdout = bytes("stdout");
    let stderr = bytes("stderr");
    let observed_at = chrono::Utc::now().to_rfc3339();
    let previous = std::fs::read(dir.join("agent-status.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .filter(|value| {
            state != "spawned" && value["phase"] == phase && value["pid"] == json!(pid)
        });
    let timestamp = |key: &str, observed: bool| {
        previous
            .as_ref()
            .and_then(|v| v.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| observed.then(|| observed_at.clone()))
    };
    // Never refresh this token by PID on a heartbeat: that could adopt a reused PID.
    let process_identity = if state == "spawned" {
        json!(pid
            .and_then(macc_core::supervisor::live::response_activity::ProcessObservation::capture))
    } else {
        previous
            .as_ref()
            .and_then(|value| value.get("process_identity"))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let last_heartbeat = if matches!(state, "spawned" | "running" | "prompt_delivered") {
        Some(observed_at.clone())
    } else {
        timestamp("last_heartbeat", false)
    };
    let activity = json!({"phase":phase,"pid":pid,"elapsed_seconds":elapsed,"state":state,"stdout_bytes":stdout,"stderr_bytes":stderr,"observed_at":observed_at,
        "process_identity":process_identity, "last_heartbeat":last_heartbeat,
        "spawned_at":timestamp("spawned_at", state == "spawned"),
        "prompt_delivered_at":timestamp("prompt_delivered_at", state == "prompt_delivered"),
        "notice":"Process liveness and output size do not prove repair progress or success"});
    write_json(&dir.join("agent-status.json"), &activity)?;
    let latest = root.join(".macc/log/supervisor/latest.json");
    let raw = match std::fs::read(&latest) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(super::io(&latest, error)),
    };
    let mut report: Value = serde_json::from_slice(&raw)
        .map_err(|e| macc_core::MaccError::Validation(e.to_string()))?;
    // Never overwrite another intervention, including after recovery/restart.
    if report
        .pointer("/intervention/log_dir")
        .and_then(Value::as_str)
        != dir.to_str()
    {
        return Ok(());
    }
    report["timestamp"] = activity["observed_at"].clone();
    report["agent_activity"] = activity.clone();
    report["intervention"]["activity"] = json!(format!(
        "AI {phase}: {state}, elapsed {elapsed}s, stdout {stdout} B / stderr {stderr} B{}",
        if stdout + stderr == 0 {
            "; awaiting first output (progress unverified)"
        } else {
            "; output available, result pending"
        }
    ));
    write_json(&dir.join("report.json"), &report)?;
    write_json(&latest, &report)?;
    let target = if config.report_output_path.is_absolute() {
        config.report_output_path.clone()
    } else {
        root.join(&config.report_output_path)
    };
    write_json(&target, &report)?;
    write_json(
        &root.join(".macc/state/supervisor-health.json"),
        &json!({"checked_at":activity["observed_at"],"health":{"status":"intervening"},"tool":config.tool,"agent_activity":activity}),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn spawn_and_delivery_are_distinct_receipts_preserved_by_heartbeats() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("response");
        std::fs::create_dir(&dir).unwrap();
        let config = SupervisorConfig::default();
        let read = || -> Value {
            serde_json::from_slice(&std::fs::read(dir.join("agent-status.json")).unwrap()).unwrap()
        };
        record(t.path(), &config, &dir, "response", Some(123), 0, "spawned").unwrap();
        let spawned = read();
        assert!(spawned["spawned_at"].is_string());
        assert!(spawned["prompt_delivered_at"].is_null());
        record(
            t.path(),
            &config,
            &dir,
            "response",
            Some(123),
            1,
            "prompt_delivered",
        )
        .unwrap();
        let delivered = read();
        assert_eq!(spawned["spawned_at"], delivered["spawned_at"]);
        assert!(delivered["prompt_delivered_at"].is_string());
        record(t.path(), &config, &dir, "response", Some(123), 5, "running").unwrap();
        let heartbeat = read();
        assert_eq!(
            heartbeat["prompt_delivered_at"],
            delivered["prompt_delivered_at"]
        );
        assert_eq!(heartbeat["process_identity"], spawned["process_identity"]);
        assert_eq!(heartbeat["state"], "running");
        assert!(heartbeat.get("success").is_none());
        record(t.path(), &config, &dir, "response", Some(456), 0, "spawned").unwrap();
        assert!(read()["prompt_delivered_at"].is_null());
        assert!(!t.path().join(".macc/log/supervisor/latest.json").exists());
    }

    #[test]
    fn silent_agent_is_visible_without_claiming_success_or_overwriting_other_incidents() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let dir = root.join(".macc/log/supervisor/test");
        std::fs::create_dir_all(&dir).unwrap();
        let latest = root.join(".macc/log/supervisor/latest.json");
        write_json(
            &latest,
            &json!({"intervention":{"log_dir":dir,"status":"repairing"}}),
        )
        .unwrap();
        record(
            root,
            &SupervisorConfig::default(),
            &dir,
            "repair",
            Some(123),
            30,
            "running",
        )
        .unwrap();
        let value: Value = serde_json::from_slice(&std::fs::read(&latest).unwrap()).unwrap();
        assert_eq!(value["intervention"]["status"], "repairing");
        assert_eq!(value["agent_activity"]["state"], "running");
        assert!(value["intervention"]["activity"]
            .as_str()
            .unwrap()
            .contains("progress unverified"));
        write_json(
            &latest,
            &json!({"intervention":{"log_dir":"other","status":"recovered"}}),
        )
        .unwrap();
        let before = std::fs::read(&latest).unwrap();
        record(
            root,
            &SupervisorConfig::default(),
            &dir,
            "repair",
            Some(123),
            35,
            "running",
        )
        .unwrap();
        assert_eq!(std::fs::read(&latest).unwrap(), before);
    }
}
