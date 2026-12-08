//! Supervisor bootstrap shared by the CLI, TUI and Web launch service.
use crate::{supervisor::instance::Instance, MaccError, Result};
use std::{
    path::Path,
    process::{Command as ProcessCommand, Stdio},
};
const COORDINATOR_SUPERVISOR_REL_PATH: &str = ".macc/state/coordinator-supervisor.json";
const POLICY: &str = ".macc/state/queue-supervision.json";
fn series(cfg: Option<&crate::config::CoordinatorConfig>) -> serde_json::Value {
    serde_json::json!([
        cfg.map(|c| c.configured_prds()).unwrap_or_default(),
        crate::config::CoordinatorConfigResolved::resolve(cfg).reference_branch
    ])
}
pub fn remember(
    paths: &crate::ProjectPaths,
    cfg: Option<&crate::config::CoordinatorConfig>,
    enabled: bool,
) -> Result<()> {
    let policy = serde_json::json!({"series":series(cfg),"enabled":enabled});
    crate::atomic_write(
        paths,
        &paths.root.join(POLICY),
        policy.to_string().as_bytes(),
    )
}
pub(crate) fn resume_enabled(
    paths: &crate::ProjectPaths,
    cfg: &crate::config::CoordinatorConfig,
) -> Result<bool> {
    let path = paths.root.join(POLICY);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let policy: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|e| MaccError::Validation(e.to_string()))?;
            Ok(policy["series"] == series(Some(cfg)) && policy["enabled"] == true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(paths.root.join(COORDINATOR_SUPERVISOR_REL_PATH).is_file())
        }
        Err(source) => Err(MaccError::Io {
            path: path.display().to_string(),
            action: "read queue supervision policy".into(),
            source,
        }),
    }
}

pub fn attach(project_root: &Path, coordinator_pid: u32) -> Result<()> {
    if let Some(instance) = Instance::running(project_root)? {
        return record_attachment(project_root, coordinator_pid, &instance);
    }
    let current_exe = std::env::current_exe().map_err(|e| MaccError::Io {
        path: project_root.to_string_lossy().into(),
        action: "resolve current executable for coordinator supervisor bootstrap".into(),
        source: e,
    })?;
    let output = ProcessCommand::new(current_exe)
        .current_dir(project_root)
        .env("MACC_INTERNAL_INVOCATION", "1")
        .arg("--cwd")
        .arg(project_root)
        .arg("supervisor")
        .arg("start")
        .arg("--daemon")
        .arg("--attach")
        .arg("--coordinator-pid")
        .arg(coordinator_pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| MaccError::Io {
            path: project_root.to_string_lossy().into(),
            action: "spawn supervisor from coordinator run --supervisor".into(),
            source: e,
        })?;

    // Another client may have registered the supervisor during bootstrap.
    if let Some(instance) = Instance::running(project_root)? {
        return record_attachment(project_root, coordinator_pid, &instance);
    }
    Err(MaccError::Validation(format!(
        "Supervisor did not register ({}). Supervisor output (warnings included): {}",
        output.status,
        crate::save::redact_secrets_in_text(&String::from_utf8_lossy(&output.stderr)).trim()
    )))
}

fn record_attachment(root: &Path, coordinator_pid: u32, instance: &Instance) -> Result<()> {
    let marker = serde_json::json!({"coordinator_pid": coordinator_pid, "supervisor_pid": instance.pid, "generation": instance.generation});
    crate::atomic_write(
        &crate::ProjectPaths::from_root(root),
        &root.join(COORDINATOR_SUPERVISOR_REL_PATH),
        marker.to_string().as_bytes(),
    )
}

pub fn stop_attached(project_root: &Path) -> Result<()> {
    let path = project_root.join(COORDINATOR_SUPERVISOR_REL_PATH);
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(MaccError::Io {
                path: path.display().to_string(),
                action: "read supervisor attachment".into(),
                source,
            })
        }
    };
    let marker: serde_json::Value =
        serde_json::from_slice(&raw).map_err(|e| MaccError::Validation(e.to_string()))?;
    if let Some(generation) = marker["generation"]
        .as_str()
        .and_then(|v| uuid::Uuid::parse_str(v).ok())
    {
        crate::supervisor::instance::stop(project_root, Some(generation))?;
    }
    if let Some(_idle) = crate::supervisor::instance::lock_if_idle(project_root)? {
        if std::fs::read(&path).ok().as_ref() == Some(&raw) {
            std::fs::remove_file(&path).map_err(|source| MaccError::Io {
                path: path.display().to_string(),
                action: "clear supervisor attachment".into(),
                source,
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_choice_overrides_old_attachment_and_is_bound_to_queue() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::ProjectPaths::from_root(temp.path());
        let mut cfg = crate::config::CoordinatorConfig::default();
        cfg.prd_files = vec!["a.json".into()];
        remember(&paths, Some(&cfg), false).unwrap();
        std::fs::write(paths.root.join(COORDINATOR_SUPERVISOR_REL_PATH), "{}").unwrap();
        assert!(!resume_enabled(&paths, &cfg).unwrap());
        remember(&paths, Some(&cfg), true).unwrap();
        assert!(resume_enabled(&paths, &cfg).unwrap());
        cfg.prd_files.push("b.json".into());
        assert!(!resume_enabled(&paths, &cfg).unwrap());
    }
}
