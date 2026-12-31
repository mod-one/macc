use crate::{MaccError, Result};
use std::path::Path;

/// A single commit parsed from `git log`.
#[derive(Debug, Clone)]
pub struct GitCommitInfo {
    pub sha: String,
    pub parents: Vec<String>,
    pub subject: String,
    pub full_message: String,
}

/// Only for object IDs obtained from verified local refs.
pub(crate) fn read_commit_range_at(
    repo_root: &Path,
    base: Option<&str>,
    head: &str,
) -> Result<Vec<GitCommitInfo>> {
    // Format: <sha>\x1f<parents>\x1f<subject>\x1f<body>\x00
    // \x1f = unit separator, \x00 = record separator
    let range = match base {
        Some(b) => format!("{}..{}", b, head),
        None => head.to_string(),
    };
    let output = super::run_git_output_mapped(
        repo_root,
        &[
            "log",
            "--no-show-signature",
            "--no-notes",
            "--topo-order",
            "--format=%H%x1f%P%x1f%s%x1f%b%x00",
            &range,
            "--",
        ],
        "read git log for commit reconciliation",
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(MaccError::Validation(format!("git log failed: {}", stderr)));
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let mut commits = Vec::new();
    for record in raw.split('\0') {
        let record = record.trim();
        if record.is_empty() {
            continue;
        }
        let parts: Vec<&str> = record.splitn(4, '\x1f').collect();
        if parts.len() < 3 {
            return Err(MaccError::Validation("Malformed Git history record".into()));
        }
        let sha = parts[0].trim().to_string();
        let parents = parts[1].split_whitespace().map(str::to_owned).collect();
        let subject = parts[2].trim().to_string();
        let body = if parts.len() == 4 {
            parts[3].trim().to_string()
        } else {
            String::new()
        };
        let full_message = if body.is_empty() {
            subject.clone()
        } else {
            format!("{}\n\n{}", subject, body)
        };
        commits.push(GitCommitInfo {
            sha,
            parents,
            subject,
            full_message,
        });
    }
    Ok(commits)
}
