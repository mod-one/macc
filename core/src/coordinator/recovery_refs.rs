//! Retention for the private backups of retained task work.
//!
//! Every retained-task reconciliation pins the worker's full content under
//! `refs/macc/recovery/<content>-<index>` (plus `-index`) and records it in
//! `.macc/log/repair-handoff/*.json`. Backups of identical content are
//! duplicates; beyond the newest few distinct ones per task they only grow the
//! repository. Refs still named by the task registry are never removed, and
//! refs without a record (or from other recovery paths) are never touched.
use crate::{MaccError, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

const PREFIX: &str = "refs/macc/recovery/";
/// Distinct backups kept per task after each new backup.
pub const AUTO_KEEP_PER_TASK: usize = 10;
/// Default for `macc coordinator recovery-refs prune`.
pub const DEFAULT_KEEP_PER_TASK: usize = 3;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Backup {
    pub task_id: String,
    pub content_ref: String,
    /// Unix seconds of its newest record.
    pub recorded_at: i64,
    #[serde(skip)]
    records: Vec<PathBuf>,
}

#[derive(Debug, Default, Serialize)]
pub struct PrunePlan {
    pub keep: Vec<Backup>,
    /// Identical content to a newer backup of the same task.
    pub duplicates: Vec<Backup>,
    /// Distinct, but older than the newest `keep_per_task`.
    pub expired: Vec<Backup>,
    /// Kept because the task registry still names them.
    pub protected: Vec<String>,
    /// Recovery refs no record attributes to a task: reported, never removed.
    pub unattributed: Vec<String>,
}

impl PrunePlan {
    pub fn removals(&self) -> impl Iterator<Item = &Backup> {
        self.duplicates.iter().chain(&self.expired)
    }

    pub fn summary(&self) -> String {
        format!(
            "{} kept, {} duplicate(s) and {} expired backup(s) to remove, {} protected by the task registry, {} unattributed ref(s) left untouched",
            self.keep.len(),
            self.duplicates.len(),
            self.expired.len(),
            self.protected.len(),
            self.unattributed.len()
        )
    }
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = crate::git::run_git_output_mapped(root, args, "inspect recovery refs").ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn backups(root: &Path) -> Result<Vec<Backup>> {
    let dir = root.join(".macc/log/repair-handoff");
    let mut by_ref: BTreeMap<String, Backup> = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(vec![]);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(record) = std::fs::read(&path)
            .map_err(|_| ())
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).map_err(|_| ()))
        else {
            continue;
        };
        let (Some(task), Some(content)) = (
            record["task_id"].as_str(),
            record["content_ref"]
                .as_str()
                .filter(|r| r.starts_with(PREFIX)),
        ) else {
            continue;
        };
        let at = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64);
        let backup = by_ref.entry(content.into()).or_insert_with(|| Backup {
            task_id: task.into(),
            content_ref: content.into(),
            recorded_at: at,
            records: vec![],
        });
        backup.recorded_at = backup.recorded_at.max(at);
        backup.records.push(path);
    }
    Ok(by_ref.into_values().collect())
}

/// Content identity: worktree tree, index tree and parent commit.
fn identity(root: &Path, content_ref: &str) -> Option<String> {
    let tree = git(root, &["rev-parse", &format!("{content_ref}^{{tree}}")])?;
    let parent = git(root, &["rev-parse", &format!("{content_ref}^")])?;
    let index = git(
        root,
        &["rev-parse", &format!("{content_ref}-index^{{tree}}")],
    )
    .unwrap_or_default();
    Some(format!("{tree}:{index}:{parent}"))
}

/// Recovery refs named anywhere in the task registry (error messages, runtime
/// extras): the operator may still need them to resolve a conflict.
pub fn registry_references(root: &Path) -> BTreeSet<String> {
    let Ok(snapshot) =
        crate::coordinator::state::coordinator_state_snapshot(root, &BTreeMap::new())
    else {
        return BTreeSet::new();
    };
    let Ok(text) = snapshot.registry.to_value().map(|v| v.to_string()) else {
        return BTreeSet::new();
    };
    let mut found = BTreeSet::new();
    let mut rest = text.as_str();
    while let Some(start) = rest.find(PREFIX) {
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_')))
            .unwrap_or(tail.len());
        found.insert(tail[..end].trim_end_matches("-index").to_string());
        rest = &tail[end..];
    }
    found
}

/// Plan which backups to remove. `only_task` limits the plan to one task.
pub fn plan(
    root: &Path,
    keep_per_task: usize,
    protected: &BTreeSet<String>,
    only_task: Option<&str>,
) -> Result<PrunePlan> {
    let mut plan = PrunePlan::default();
    let all = backups(root)?;
    let attributed: HashSet<&str> = all.iter().map(|b| b.content_ref.as_str()).collect();
    if only_task.is_none() {
        let refs = git(root, &["for-each-ref", "--format=%(refname)", PREFIX]).unwrap_or_default();
        plan.unattributed = refs
            .lines()
            .filter(|r| !r.ends_with("-index"))
            .filter(|r| !attributed.contains(r))
            .map(str::to_string)
            .collect();
    }
    let mut by_task: BTreeMap<&str, Vec<&Backup>> = BTreeMap::new();
    for backup in &all {
        if only_task.is_some_and(|t| t != backup.task_id) {
            continue;
        }
        by_task.entry(&backup.task_id).or_default().push(backup);
    }
    for (_, mut list) in by_task {
        list.sort_by(|a, b| {
            b.recorded_at
                .cmp(&a.recorded_at)
                .then(b.content_ref.cmp(&a.content_ref))
        });
        // Protected backups are seen first: newer identical copies of them
        // are duplicates. They do not use the per-task quota.
        let mut seen = HashSet::new();
        for backup in list.iter().filter(|b| protected.contains(&b.content_ref)) {
            plan.protected.push(backup.content_ref.clone());
            if let Some(id) = identity(root, &backup.content_ref) {
                seen.insert(id);
            }
        }
        let mut distinct = 0;
        for backup in list
            .into_iter()
            .filter(|b| !protected.contains(&b.content_ref))
        {
            // A missing ref leaves only a stale record: drop it with the plan.
            match identity(root, &backup.content_ref) {
                Some(id) if !seen.insert(id.clone()) => plan.duplicates.push(backup.clone()),
                Some(_) if distinct >= keep_per_task => plan.expired.push(backup.clone()),
                Some(_) => {
                    distinct += 1;
                    plan.keep.push(backup.clone());
                }
                None => plan.duplicates.push(backup.clone()),
            }
        }
    }
    Ok(plan)
}

/// Delete the planned refs (content and index) and their records.
pub fn apply(root: &Path, plan: &PrunePlan) -> Result<usize> {
    let mut removed = 0;
    for backup in plan.removals() {
        for name in [
            backup.content_ref.clone(),
            format!("{}-index", backup.content_ref),
        ] {
            if git(root, &["rev-parse", "--verify", "--quiet", &name]).is_some() {
                git(root, &["update-ref", "-d", &name]).ok_or_else(|| {
                    MaccError::Validation(format!("Cannot delete recovery ref {name}"))
                })?;
            }
        }
        for record in &backup.records {
            let _ = std::fs::remove_file(record);
        }
        removed += 1;
    }
    Ok(removed)
}

/// Retention applied after each new backup: duplicates and all but the newest
/// [`AUTO_KEEP_PER_TASK`] distinct backups of `task_id`; `current` is kept.
pub(crate) fn retain_for_task(root: &Path, task_id: &str, current: &str) {
    let protected = BTreeSet::from([current.to_string()]);
    if let Ok(plan) = plan(root, AUTO_KEEP_PER_TASK, &protected, Some(task_id)) {
        if let Err(error) = apply(root, &plan) {
            tracing::warn!(task_id, %error, "Recovery backup retention failed; backups kept");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn backup(root: &Path, task: &str, content: &str, n: usize) -> String {
        std::fs::write(root.join("f.txt"), content).unwrap();
        run(root, &["add", "f.txt"]);
        let tree = run(root, &["write-tree"]);
        let head = run(root, &["rev-parse", "HEAD"]);
        let commit = run(
            root,
            &[
                "commit-tree",
                &tree,
                "-p",
                &head,
                "-m",
                &format!("backup {n}"),
            ],
        );
        let name = format!("{PREFIX}{commit}-{n}");
        run(root, &["update-ref", &name, &commit]);
        let dir = root.join(".macc/log/repair-handoff");
        std::fs::create_dir_all(&dir).unwrap();
        let record = dir.join(format!("{n}.json"));
        std::fs::write(
            &record,
            serde_json::json!({"task_id":task,"content_ref":name}).to_string(),
        )
        .unwrap();
        // Distinct, increasing record times.
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000 + n as u64);
        std::fs::File::options()
            .write(true)
            .open(&record)
            .unwrap()
            .set_modified(t)
            .unwrap();
        name
    }

    #[test]
    fn duplicates_and_old_backups_go_registry_named_and_unattributed_stay() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        run(root, &["init", "-q", "-b", "main"]);
        run(root, &["config", "user.email", "t@example.com"]);
        run(root, &["config", "user.name", "T"]);
        std::fs::write(root.join("f.txt"), "base").unwrap();
        run(root, &["add", "f.txt"]);
        run(root, &["commit", "-qm", "base"]);
        // The loop: the same content backed up again and again.
        let dup: Vec<_> = (0..6).map(|n| backup(root, "A", "same", n)).collect();
        let distinct: Vec<_> = (6..10)
            .map(|n| backup(root, "A", &format!("v{n}"), n))
            .collect();
        let other = backup(root, "B", "b", 10);
        let foreign = format!("{PREFIX}ownership-token");
        let head = run(root, &["rev-parse", "HEAD"]);
        run(root, &["update-ref", &foreign, &head]);

        let protected = BTreeSet::from([dup[0].clone()]);
        let plan = plan(root, 2, &protected, None).unwrap();
        assert_eq!(plan.protected, vec![dup[0].clone()]);
        // The oldest copy is protected: its five newer identical copies are
        // duplicates of it.
        assert_eq!(plan.duplicates.len(), 5, "{}", plan.summary());
        assert_eq!(plan.unattributed, vec![foreign.clone()]);
        let kept: Vec<_> = plan.keep.iter().map(|b| b.content_ref.clone()).collect();
        assert!(kept.contains(&distinct[3]) && kept.contains(&distinct[2]));
        assert!(kept.contains(&other));
        assert_eq!(plan.expired.len(), 2);

        assert_eq!(apply(root, &plan).unwrap(), 7);
        let left = run(root, &["for-each-ref", "--format=%(refname)", PREFIX]);
        assert!(left.contains(&dup[0]) && left.contains(&foreign) && left.contains(&other));
        assert!(!left.contains(&distinct[0]));
        assert_eq!(apply(root, &plan).unwrap(), 7, "idempotent");
        let again = super::plan(root, 2, &protected, None).unwrap();
        assert_eq!(again.removals().count(), 0, "{}", again.summary());
    }
}
