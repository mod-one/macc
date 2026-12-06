//! Publish one governed PRD through its own editor branch. The outbox persists
//! the base and editor identity before Git runs, then the candidate SHA before
//! publication. Either step can therefore be replayed after process loss.
use super::{error, graph::projection_path, Plan, Store};
use rusqlite::OptionalExtension;
mod editor;
use crate::{git, Result};
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::Path;

#[derive(Serialize, Deserialize)]
pub(super) struct Publication {
    editor: uuid::Uuid,
    base: String,
    version: u64,
    commit: Option<String>,
}

fn run(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = git::run_git_output_mapped(root, args, "publish approved PRD")?;
    if !output.status.success() {
        return Err(error(format!(
            "PRD publication in {} ({}): {}",
            root.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}

fn git_id(root: &Path, args: &[&str]) -> Result<String> {
    let output = run(root, args)?;
    let id = std::str::from_utf8(&output).unwrap_or_default().trim();
    if !valid_id(id) {
        return Err(error("Expected a Git object ID for PRD publication"));
    }
    Ok(id.to_owned())
}

fn valid_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|c| c.is_ascii_hexdigit())
}

fn entry(root: &Path, revision: &str, path: &str) -> Result<Vec<u8>> {
    run(
        root,
        &["--literal-pathspecs", "ls-tree", "-z", revision, "--", path],
    )
}

pub(super) fn blob(root: &Path, revision: &str, path: &str) -> Result<Option<Vec<u8>>> {
    let entry = entry(root, revision, path)?;
    if entry.is_empty() {
        return Ok(None);
    }
    if !entry.starts_with(b"100644 blob ") {
        return Err(error(format!("PRD {path} must be a regular Git file")));
    }
    run(root, &["cat-file", "blob", &format!("{revision}:{path}")]).map(Some)
}

/// The reference may be held in another checkout, or have no checkout. Do
/// not use (or overwrite) the primary checkout's copy from a different branch.
pub(crate) fn reference_source(root: &Path, plan: &Plan) -> Result<Option<Vec<u8>>> {
    if let Some(holder) = git::worktrees_for_branch(root, &plan.reference_branch)?.first() {
        let path = projection_path(holder, &plan.source)?;
        return match std::fs::read(&path) {
            Ok(raw) => Ok(Some(raw)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(error(format!("Cannot read {}: {e}", path.display()))),
        };
    }
    let reference = format!("refs/heads/{}", plan.reference_branch);
    if git::resolve_ref(root, &reference).is_none() {
        return Err(error(format!(
            "No Git reference branch {} for PRD {}. Commit the initial PRD before publishing.",
            plan.reference_branch, plan.source
        )));
    }
    blob(root, &reference, &plan.source)
}

/// Restore only a missing tracked export whose index and committed bytes
/// already agree. Staged deletions and changes remain under operator control.
fn restore_committed(root: &Path, plan: &Plan) -> Result<Option<Vec<u8>>> {
    let reference = format!("refs/heads/{}", plan.reference_branch);
    let holders = git::worktrees_for_branch(root, &plan.reference_branch)?;
    let Some(root) = holders.first() else {
        return Ok(None);
    };
    if git::resolve_ref(root, &reference).is_none() {
        return Ok(None);
    }
    let Some(bytes) = blob(root, &reference, &plan.source)? else {
        return Ok(None);
    };
    if !serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(|value| value == plan.graph) {
        return Ok(None);
    }
    run(
        root,
        &[
            "--literal-pathspecs",
            "diff",
            "--cached",
            "--quiet",
            &reference,
            "--",
            &plan.source,
        ],
    )?;
    // checkout-index without --force also preserves a file created concurrently.
    run(
        root,
        &["--literal-pathspecs", "checkout-index", "--", &plan.source],
    )?;
    Ok(Some(bytes))
}

pub(super) enum Step {
    Pending(Publication),
    Published(Vec<u8>, Option<String>),
}

pub(super) fn advance(
    root: &Path,
    plan: &Plan,
    current: Option<Vec<u8>>,
    needs_write: bool,
    publication: Option<Publication>,
) -> Result<Step> {
    let Some(mut editor) = publication else {
        if let Some(bytes) = current.as_ref().filter(|_| !needs_write) {
            // Merely importing an operator edit never authorizes a Git commit.
            return Ok(Step::Published(bytes.clone(), None));
        }
        if current.is_none() {
            if let Some(restored) = restore_committed(root, plan)? {
                return Ok(Step::Published(restored, None));
            }
        }
        return Ok(Step::Pending(Publication::prepare(
            root,
            plan,
            current.as_deref(),
        )?));
    };
    for object in std::iter::once(&editor.base).chain(editor.commit.iter()) {
        if !valid_id(object) {
            return Err(error("Invalid Git object in retained PRD publication"));
        }
    }
    let proposed = serde_json::to_vec_pretty(&plan.graph).map_err(|e| error(e.to_string()))?;
    if let Some(sha) = &editor.commit {
        editor.publish(root, plan, &proposed, sha)?;
        Ok(Step::Published(proposed, editor.commit))
    } else {
        editor.commit = Some(editor.commit(root, plan, &proposed)?);
        Ok(Step::Pending(editor))
    }
}

impl Publication {
    fn prepare(root: &Path, plan: &Plan, previous: Option<&[u8]>) -> Result<Self> {
        let base = git::resolve_ref(root, &format!("refs/heads/{}", plan.reference_branch))
            .ok_or_else(|| {
                error(format!(
                "Commit the initial project and PRD on reference branch {} before publishing {}",
                plan.reference_branch, plan.source
            ))
            })?;
        let original = blob(root, &base, &plan.source)?;
        if original.as_deref() != previous {
            return Err(error(format!(
                "PRD {} differs from its Git baseline on {}. Preserve and reconcile the local file before retrying publication.",
                plan.source, plan.reference_branch
            )));
        }
        Ok(Self {
            base,
            version: plan.graph_version,
            editor: uuid::Uuid::new_v4(),
            commit: None,
        })
    }

    pub(super) fn version(&self) -> u64 {
        self.version
    }
}

/// A retained worker consumes the approved contract through its scoped PRD.
/// Publishing that document alone must not replace its index or invalidate
/// the checkpoint for its unfinished implementation.
pub(crate) struct PublishedPrd {
    source: String,
    commit: String,
}

impl PublishedPrd {
    pub(super) fn commit(&self) -> &str {
        &self.commit
    }

    pub(super) fn for_decision(decision: &super::Decision) -> Option<Self> {
        if decision.status != "resolved" {
            return None;
        }
        let (_, binding) = decision.selected_publication()?;
        Some(Self {
            source: binding.edit.source.clone(),
            commit: binding.git_commit.clone()?,
        })
    }

    pub(super) fn for_plan(store: &Store, plan: &Plan) -> Result<Option<Self>> {
        let commit: Option<String> = super::store::sql(store.db.query_row(
            "SELECT json_extract(payload,'$.git_commit') FROM events WHERE plan_id=?1 AND kind='graph.projection.rebuilt' AND json_extract(payload,'$.version')=?2 AND json_type(payload,'$.git_commit')='text' ORDER BY seq DESC LIMIT 1",
            rusqlite::params![plan.id, plan.graph_version], |r| r.get(0)
        ).optional())?;
        Ok(commit.map(|commit| Self {
            source: plan.source.clone(),
            commit,
        }))
    }

    pub(crate) fn is_only_reference_change(
        &self,
        root: &Path,
        worker: &str,
        reference: &str,
    ) -> Result<bool> {
        if !valid_id(&self.commit)
            || !git::merge_base_is_ancestor(root, &self.commit, reference)?
            || entry(root, reference, &self.source)? != entry(root, &self.commit, &self.source)?
        {
            return Ok(false);
        }
        let common = run(root, &["merge-base", "--all", worker, reference])?;
        let common = std::str::from_utf8(&common).unwrap_or_default().trim();
        if !valid_id(common) {
            return Ok(false);
        }
        Publication::only_prd_changed(root, common, reference, &self.source, true)
    }
}
