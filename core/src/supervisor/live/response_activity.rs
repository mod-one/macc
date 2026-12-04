//! Observational records only. These never authorize, claim or complete a job.
use crate::{coordinator::decisions, MaccError, ProjectPaths, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A PID alone can belong to a replacement process. This token is captured once.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessObservation {
    pub pid: u32,
    pub birth: String,
}

impl ProcessObservation {
    pub fn capture(pid: u32) -> Option<Self> {
        crate::process_ownership::process_identity(i64::from(pid)).map(|birth| Self { pid, birth })
    }

    pub(super) fn alive(&self) -> bool {
        Self::capture(self.pid).as_ref() == Some(self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupervisorObservation {
    pub instance: crate::supervisor::instance::Instance,
    pub process: ProcessObservation,
}

impl SupervisorObservation {
    /// Only the registered process may describe itself as this job's claimant.
    /// Observation does not acquire a lock or grant execution authority.
    pub fn current(root: &Path) -> Result<Option<Self>> {
        let Some(instance) = crate::supervisor::instance::Instance::observed_running(root)?
            .filter(|instance| instance.pid == std::process::id())
        else {
            return Ok(None);
        };
        Ok(ProcessObservation::capture(instance.pid).map(|process| Self { instance, process }))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseActivity {
    pub job_id: String,
    pub attempt: u32,
    pub owner: String,
    /// Legacy records without a claimant observation cannot establish activity.
    #[serde(default)]
    pub supervisor: Option<SupervisorObservation>,
    pub phase: String,
    pub started_at: String,
    pub phase_started_at: String,
    pub tool: String,
    pub model: String,
    pub effort: String,
    pub log_dir: PathBuf,
    pub worktree: Option<PathBuf>,
}

fn path(root: &Path, id: &str) -> PathBuf {
    // Hash rather than interpolate IDs into a path, including imported IDs.
    let name = decisions::evidence_digest(id.as_bytes()).replace(':', "_");
    root.join(".macc/state/supervisor-response-activity")
        .join(format!("{name}.json"))
}

impl ResponseActivity {
    pub fn write(&self, root: &Path) -> Result<()> {
        let bytes = serde_json::to_vec(self).map_err(|e| MaccError::Validation(e.to_string()))?;
        crate::atomic_write(
            &ProjectPaths::from_root(root),
            &path(root, &self.job_id),
            &bytes,
        )
    }

    pub(super) fn read(root: &Path, job: &decisions::SupervisedResponse) -> Result<Option<Self>> {
        let file = path(root, &job.id);
        let raw = match std::fs::read(&file) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(MaccError::Io {
                    path: file.display().to_string(),
                    action: "read response activity".into(),
                    source,
                })
            }
        };
        let record: Self =
            serde_json::from_slice(&raw).map_err(|e| MaccError::Validation(e.to_string()))?;
        Ok((record.job_id == job.id
            && record.attempt == job.attempts
            && job
                .owner
                .as_ref()
                .is_none_or(|owner| owner == &record.owner))
        .then_some(record))
    }
}
