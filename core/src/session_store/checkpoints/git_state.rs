//! Read-only repository evidence. No checkout, staging, commit or cleanup.
pub(super) mod identities;
use super::super::{authority_lock::Publication, digest, error};
use crate::Result;
use serde_json::Value;
use std::{collections::BTreeMap, path::Path, process::Command};
#[derive(Clone)]
pub(super) struct GitState {
    pub revision: String,
    pub branch: String,
    pub digest: String,
    pub content_digest: String,
    pub committed_content_digest: Option<String>,
    pub changed: Vec<String>,
}
/// A cold stat cache must never turn a diff or status probe into an index writer.
pub(super) fn evidence_command() -> Command {
    let mut command = Command::new("git");
    command.env("GIT_OPTIONAL_LOCKS", "0");
    command
}
pub(super) fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut command = evidence_command();
    let _index = if args.first() == Some(&"diff") && !args.contains(&"--cached") {
        let copy = crate::git::EvidenceIndex::copy(root)?;
        command.env("GIT_INDEX_FILE", copy.path());
        Some(copy)
    } else {
        None
    };
    let out = command
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|e| error(e.to_string()))?;
    if !out.status.success() {
        return Err(error(format!(
            "Checkpoint Git evidence unavailable: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    Ok(out.stdout)
}
pub(super) fn text(root: &Path, args: &[&str]) -> Result<String> {
    String::from_utf8(git(root, args)?)
        .map(|s| s.trim().to_string())
        .map_err(|e| error(e.to_string()))
}
fn names(bytes: &[u8]) -> Result<Vec<String>> {
    bytes
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| {
            String::from_utf8(p.to_vec())
                .map_err(|_| error("Non-UTF8 filename requires checkpoint reconciliation"))
        })
        .collect()
}
fn verify_operations(root: &Path, allow_merge: bool) -> Result<()> {
    for operation in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge",
        "rebase-apply",
    ] {
        let location = git(
            root,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                operation,
            ],
        )?;
        if !(allow_merge && operation == "MERGE_HEAD")
            && Path::new(String::from_utf8_lossy(&location).trim()).exists()
        {
            return Err(error(format!(
                "Incomplete Git operation {operation}; retained work was preserved"
            )));
        }
    }
    Ok(())
}
/// Detect writes during the full content scan without hashing gigabytes while
/// holding the session authority. Include index stages, deletions and new files.
pub(super) fn stamp(
    root: &Path,
    allow_merge: bool,
    mut publication: Option<&mut Publication>,
) -> Result<String> {
    let start = std::time::Instant::now();
    let result = stamp_inner(root, allow_merge, publication.as_deref_mut());
    if let Some(stats) = publication {
        stats.stamp_time += start.elapsed();
    }
    result
}

fn stamp_inner(
    root: &Path,
    allow_merge: bool,
    publication: Option<&mut Publication>,
) -> Result<String> {
    verify_operations(root, allow_merge)?;
    let mut bytes = git(root, &["ls-files", "--stage", "-z"])?;
    let index_bytes = bytes.len();
    for args in [
        vec!["rev-parse", "HEAD"],
        vec!["rev-parse", "--symbolic-full-name", "HEAD"],
    ] {
        bytes.extend(git(root, &args)?);
    }
    let mut paths = names(&git(
        root,
        &["ls-files", "-co", "--exclude-standard", "-z"],
    )?)?;
    paths.retain(|p| !p.starts_with(".macc/"));
    paths.sort_unstable();
    let publishing = publication.is_some();
    if let Some(stats) = publication {
        stats.path_count += paths.len();
        stats.index_bytes += index_bytes;
    }
    identities::digest_paths(root, &bytes, &paths, publishing)
}
pub(super) fn file_identity(path: &Path, bytes: &mut Vec<u8>) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) => {
            bytes.extend(m.len().to_le_bytes());
            bytes.extend(
                format!("{:?}", m.modified().map_err(|e| error(e.to_string()))?).as_bytes(),
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                bytes.extend(m.ino().to_le_bytes());
                bytes.extend(m.ctime().to_le_bytes());
                bytes.extend(m.ctime_nsec().to_le_bytes());
                bytes.extend(m.mode().to_le_bytes());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bytes.push(0),
        Err(e) => return Err(error(e.to_string())),
    }
    Ok(())
}

pub(super) fn snapshot(root: &Path) -> Result<GitState> {
    snapshot_for(root, None)
}
pub(super) fn snapshot_for(
    root: &Path,
    repair: Option<&super::merge_repair::MergeRepair>,
) -> Result<GitState> {
    snapshot_inner(root, repair, None)
}
#[cfg(test)]
thread_local! {
    pub(super) static ON_SCAN: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

pub(super) fn snapshot_inner(
    root: &Path,
    repair: Option<&super::merge_repair::MergeRepair>,
    parent: Option<&str>,
) -> Result<GitState> {
    #[cfg(test)]
    if let Some(hook) = ON_SCAN.take() {
        hook();
    }
    if repair.is_none() && !git(root, &["ls-files", "--unmerged", "-z"])?.is_empty() {
        return Err(error(
            "Unresolved Git index entries require reconciliation before checkpoint restore",
        ));
    }
    verify_operations(root, repair.is_some() || parent.is_some())?;
    let revision = String::from_utf8_lossy(&git(root, &["rev-parse", "HEAD"])?)
        .trim()
        .to_string();
    let branch = if let Some(repair) = repair {
        format!("merge:{}:{}", repair.base_revision, repair.feature_revision)
    } else {
        text(root, &["symbolic-ref", "--short", "HEAD"])?
    };
    // Index identity captures partially staged changes independently of file bytes.
    let mut index = git(root, &["ls-files", "--stage", "-z"])?;
    if let Some(parent) = parent {
        if text(root, &["rev-parse", "MERGE_HEAD"])? != parent {
            return Err(error("Merge parent changed during checkpoint"));
        }
        index.extend_from_slice(parent.as_bytes());
    }
    let mut evidence = Vec::new();
    let mut deleted = Vec::new();
    let mut files = names(&git(
        root,
        &["ls-files", "-co", "--exclude-standard", "-z"],
    )?)?;
    files.sort();
    files.dedup();
    if files.len() > 100_000 {
        return Err(error("Checkpoint file inventory exceeds safety bound"));
    }
    for name in files {
        // Runtime state is never part of the implementation digest.
        if name == ".macc" || name.starts_with(".macc/") || name == "worktree.prd.json" {
            continue;
        }
        let path = root.join(&name);
        let start = evidence.len();
        evidence.extend_from_slice(name.as_bytes());
        evidence.push(0);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    evidence.extend_from_slice(&meta.permissions().mode().to_le_bytes());
                }
                if meta.is_symlink() {
                    evidence.extend_from_slice(
                        std::fs::read_link(path)
                            .map_err(|e| error(e.to_string()))?
                            .to_string_lossy()
                            .as_bytes(),
                    );
                } else if meta.is_file() {
                    if meta.len() > 64 * 1024 * 1024 {
                        return Err(error("Checkpoint file exceeds 64 MiB hashing bound"));
                    }
                    evidence.extend_from_slice(
                        digest(&std::fs::read(path).map_err(|e| error(e.to_string()))?).as_bytes(),
                    );
                } else {
                    return Err(error(
                        "Checkpoint cannot verify submodules or special files",
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                evidence.extend_from_slice(b"deleted");
                deleted.push(start..evidence.len() + 1);
            }
            Err(e) => return Err(error(e.to_string())),
        }
        evidence.push(0);
    }
    // A deleted tracked path leaves an explicit marker until the commit
    // removes it from the index. Keep the ordinary checkpoint digest intact.
    let committed_content_digest = (!deleted.is_empty()).then(|| {
        let mut present = Vec::with_capacity(evidence.len());
        let mut offset = 0;
        for range in deleted {
            present.extend_from_slice(&evidence[offset..range.start]);
            offset = range.end;
        }
        present.extend_from_slice(&evidence[offset..]);
        digest(&present)
    });
    let changed = changed_paths(root)?;
    Ok(GitState {
        revision,
        branch,
        committed_content_digest,
        content_digest: digest(&evidence),
        digest: digest(&[index.as_slice(), evidence.as_slice()].concat()),
        changed,
    })
}
pub(super) fn changed_paths(root: &Path) -> Result<Vec<String>> {
    let mut changed = names(&git(
        root,
        &["diff", "--name-only", "--no-renames", "HEAD", "-z"],
    )?)?;
    // A staged edit can be reversed only in the working copy. A diff against
    // HEAD alone would omit the path and lose the staged version on transfer.
    changed.extend(names(&git(
        root,
        &[
            "diff",
            "--cached",
            "--name-only",
            "--no-renames",
            "HEAD",
            "-z",
        ],
    )?)?);
    changed.extend(names(&git(
        root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?)?);
    changed.retain(|p| !p.starts_with(".macc/") && p != "worktree.prd.json");
    changed.sort();
    changed.dedup();
    Ok(changed)
}
pub(super) fn task_sources(root: &Path, task: &str) -> Result<(Value, BTreeMap<String, String>)> {
    task_sources_from(root, task, worker_prd(root)?)
}

/// Explicit sources (including the worker PRD) can be ignored by Git. Track
/// both sides of a contract transition even when their reference lists differ.
/// Only the full scan decides which projections are mandatory: a superseded
/// contract can legitimately refer to a file removed by the new plan.
pub(super) fn reference_stamp<'a>(
    source: &Path,
    task_id: &str,
    contracts: impl IntoIterator<Item = &'a Value>,
) -> Result<String> {
    let mut identities = Vec::new();
    file_identity(&source.join("worktree.prd.json"), &mut identities)?;
    let mut names = std::collections::BTreeSet::new();
    for contract in contracts {
        if let Some(task) = contract["tasks"]
            .as_array()
            .and_then(|tasks| tasks.iter().find(|t| t["id"] == task_id))
        {
            names.extend(reference_names(task));
        }
    }
    for name in names {
        identities.extend(name.as_bytes());
        identities.push(0);
        match reference_path(source, name) {
            Ok(path) => {
                identities.extend(path.as_os_str().as_encoded_bytes());
                identities.push(0);
                file_identity(&path, &mut identities)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => identities.push(0),
            Err(e) => return Err(error(format!("Checkpoint source {name}: {e}"))),
        }
    }
    Ok(digest(&identities))
}

pub(super) fn worker_prd(root: &Path) -> Result<Value> {
    let path = root.join("worktree.prd.json");
    let raw = std::fs::read(path)
        .map_err(|e| error(format!("Mandatory worktree.prd.json unavailable: {e}")))?;
    if raw.len() > 1024 * 1024 {
        return Err(error("Task PRD exceeds checkpoint input bound"));
    }
    serde_json::from_slice(&raw).map_err(|e| error(e.to_string()))
}

/// Normalize and hash the projected contract without writing the worker.
pub(super) fn task_sources_from(
    root: &Path,
    task: &str,
    mut prd: Value,
) -> Result<(Value, BTreeMap<String, String>)> {
    let mut selected = prd["tasks"]
        .as_array()
        .and_then(|a| a.iter().find(|t| t["id"] == task))
        .cloned()
        .ok_or_else(|| error("Checkpoint task is absent from the worktree PRD"))?;
    if let Some(object) = selected.as_object_mut() {
        for key in [
            "state",
            "task_runtime",
            "task_worktree",
            "task_tool",
            "coordinator",
            "passes",
            "updated_at",
            "state_changed_at",
            "review",
        ] {
            object.remove(key);
        }
    }
    prd["tasks"] = serde_json::json!([selected]);
    let mut hashes = BTreeMap::new();
    hashes.insert(
        "worktree.prd.json".into(),
        digest(prd.to_string().as_bytes()),
    );
    for rel in reference_names(&prd["tasks"][0]) {
        let path = reference_path(root, rel)
            .map_err(|e| error(format!("Checkpoint source {rel}: {e}")))?;
        let bytes = std::fs::read(path).map_err(|e| error(e.to_string()))?;
        hashes.insert(rel.to_owned(), digest(&bytes));
    }
    Ok((prd, hashes))
}

pub(super) fn reference_path(root: &Path, rel: &str) -> std::io::Result<std::path::PathBuf> {
    let source = root.join(rel).canonicalize()?;
    if !source.starts_with(root.canonicalize()?) {
        return Err(std::io::Error::other(
            "Checkpoint source escapes the execution root",
        ));
    }
    Ok(source)
}

pub(super) fn reference_names(selected: &Value) -> std::collections::BTreeSet<&str> {
    let mut paths = std::collections::BTreeSet::new();
    // Only explicit source paths are opened; never follow arbitrary PRD prose.
    for key in ["source_refs", "spec_files", "references"] {
        if let Some(refs) = selected[key].as_array() {
            for reference in refs.iter().filter_map(Value::as_str) {
                let rel = reference
                    .strip_prefix("spec:")
                    .unwrap_or(reference)
                    .split('#')
                    .next()
                    .unwrap_or("");
                if rel.contains("://") || rel.starts_with("prd:") || rel.starts_with("log:") {
                    continue;
                }
                paths.insert(rel);
            }
        }
    }
    paths
}

pub(super) fn verify_repository(root: &Path, worktree: &Path) -> Result<()> {
    fn common(path: &Path) -> Result<std::path::PathBuf> {
        let out = git(
            path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        Path::new(String::from_utf8_lossy(&out).trim())
            .canonicalize()
            .map_err(|e| error(e.to_string()))
    }
    if common(root)? != common(worktree)? {
        return Err(error("Checkpoint worktree belongs to another Git project"));
    }
    if let Some(metadata) = crate::read_worktree_metadata(worktree)? {
        let branch = String::from_utf8_lossy(&git(worktree, &["symbolic-ref", "--short", "HEAD"])?)
            .trim()
            .to_string();
        if metadata.branch != branch {
            return Err(error(
                "Retained worktree branch differs from its MACC identity",
            ));
        }
    }
    Ok(())
}
pub(super) fn descends_from(root: &Path, revision: &str) -> bool {
    evidence_command()
        .arg("-C")
        .arg(root)
        .args(["merge-base", "--is-ancestor", revision, "HEAD"])
        .status()
        .is_ok_and(|s| s.success())
}
