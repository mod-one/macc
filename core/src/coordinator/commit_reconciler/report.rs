use crate::{MaccError, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncBranchStatus {
    Merged,
    Conflict,
    BaseMoved,
    MergeFailed,
    SkippedNoTaskTags,
    SkippedTaskState,
}

impl SyncBranchStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncBranchStatus::Merged => "merged",
            SyncBranchStatus::Conflict => "conflict",
            SyncBranchStatus::BaseMoved => "base_moved",
            SyncBranchStatus::MergeFailed => "merge_failed",
            SyncBranchStatus::SkippedNoTaskTags => "skipped_no_task_tags",
            SyncBranchStatus::SkippedTaskState => "skipped_task_state",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncBranchResult {
    pub branch: String,
    pub discovered_task_ids: Vec<String>,
    pub merged_task_ids: Vec<String>,
    pub status: SyncBranchStatus,
    #[serde(default)]
    pub paths: Vec<String>,
    pub detail: Option<String>,
}

impl SyncBranchStatus {
    pub fn failed(self) -> bool {
        matches!(self, Self::Conflict | Self::BaseMoved | Self::MergeFailed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncOutcome {
    Success,
    Partial,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncReport {
    pub reference_branch: String,
    pub outcome: SyncOutcome,
    pub branches: Vec<SyncBranchResult>,
}

impl SyncReport {
    pub(crate) fn new(reference: &str, branches: Vec<SyncBranchResult>) -> Self {
        let outcome = if !branches.iter().any(|b| b.status.failed()) {
            SyncOutcome::Success
        } else if branches
            .iter()
            .any(|b| b.status == SyncBranchStatus::Merged)
        {
            SyncOutcome::Partial
        } else {
            SyncOutcome::Failed
        };
        Self {
            reference_branch: reference.into(),
            outcome,
            branches,
        }
    }

    pub(crate) fn into_result(self) -> Result<Self> {
        match self.outcome {
            SyncOutcome::Success => Ok(self),
            _ => Err(MaccError::SyncPublication(Box::new(self))),
        }
    }
}

impl fmt::Display for SyncReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self.outcome {
            SyncOutcome::Success => "completed",
            SyncOutcome::Partial => "partially completed",
            SyncOutcome::Failed => "failed",
        };
        write!(f, "Sync {label} on {}", self.reference_branch)?;
        for branch in &self.branches {
            write!(f, "\n  {}  {}", branch.status.as_str(), branch.branch)?;
            if !branch.discovered_task_ids.is_empty() {
                write!(f, " [{}]", branch.discovered_task_ids.join(", "))?;
            }
            for path in &branch.paths {
                if path.chars().any(char::is_control) {
                    write!(f, "\n    {path:?}")?;
                } else {
                    write!(f, "\n    {path}")?;
                }
            }
            if let Some(reason) = branch.detail.as_deref().and_then(|d| d.lines().next()) {
                write!(f, "\n    {reason}")?;
            }
        }
        if self
            .branches
            .iter()
            .any(|b| b.status == SyncBranchStatus::Conflict)
        {
            write!(
                f,
                "\nResolve the conflicts on the source branches, then retry macc coordinator sync."
            )?;
        }
        Ok(())
    }
}
