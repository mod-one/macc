//! Delivery proofs on one reference tip, in Git's newest-first topological order.
use crate::git::history::GitCommitInfo;
use crate::MaccError;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MARKER: &str = "This reverts commit ";

pub(crate) fn is_revert(message: &str) -> bool {
    let subject = message
        .lines()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    subject.starts_with("revert ")
        || subject.starts_with("reapply \"")
        || subject.starts_with("revert:")
        || message.lines().any(|line| line.starts_with(MARKER))
}

fn ambiguous(commit: &GitCommitInfo, reason: &str) -> String {
    format!(
        "Delivery verification required for {} ({}). {reason}. Inspect `git show {}` and verify the reverted changes before retrying sync.",
        commit.sha, commit.subject, commit.sha
    )
}

type Graph<'a> = HashMap<&'a str, &'a GitCommitInfo>;

/// Stop at the requested ancestor for the common single-commit case.
/// An unrestricted walk is needed only for a reverted merge.
fn ancestors<'a>(graph: &Graph<'a>, start: &'a str, stop: Option<&str>) -> HashSet<&'a str> {
    let mut pending = vec![start];
    let mut seen = HashSet::new();
    while let Some(sha) = pending.pop() {
        if seen.insert(sha) {
            if Some(sha) == stop {
                break;
            }
            if let Some(commit) = graph.get(sha) {
                pending.extend(commit.parents.iter().map(String::as_str));
            }
        }
    }
    seen
}

fn contains(graph: &Graph<'_>, descendant: &str, ancestor: &str) -> bool {
    ancestors(graph, descendant, Some(ancestor)).contains(ancestor)
}

/// A merge revert removes only what the merge introduced relative to its mainline.
fn targets<'a>(
    graph: &Graph<'a>,
    undo: &'a GitCommitInfo,
) -> Result<Vec<&'a GitCommitInfo>, String> {
    let mut lines = undo.full_message.lines();
    let marker = lines
        .find_map(|line| line.strip_prefix(MARKER))
        .ok_or_else(|| ambiguous(undo, "Missing Git revert target"))?;
    let mainline = marker.ends_with(", reversing");
    let sha = marker
        .strip_suffix(", reversing")
        .or_else(|| marker.strip_suffix('.'))
        .ok_or_else(|| ambiguous(undo, "Malformed Git revert target"))?;
    let parent = mainline
        .then(|| {
            lines
                .next()
                .and_then(|line| line.strip_prefix("changes made to ")?.strip_suffix('.'))
        })
        .flatten();
    let Some(&target) = graph.get(sha) else {
        return Err(ambiguous(
            undo,
            "Target is missing or abbreviated. Check that the full history is available",
        ));
    };
    if lines.any(|line| line.starts_with(MARKER))
        || sha == undo.sha
        || !contains(graph, &undo.sha, sha)
    {
        return Err(ambiguous(
            undo,
            "Expected a single target in the commit's ancestry",
        ));
    }
    if !mainline && target.parents.len() <= 1 {
        return Ok(vec![target]);
    }
    let Some(parent) =
        parent.filter(|p| target.parents.len() > 1 && target.parents.iter().any(|s| s == p))
    else {
        return Err(ambiguous(
            undo,
            "Cannot verify the mainline parent of the reverted merge",
        ));
    };
    let included = ancestors(graph, sha, None);
    let retained = ancestors(graph, parent, None);
    included
        .difference(&retained)
        .map(|key| {
            graph
                .get(key)
                .copied()
                .ok_or_else(|| ambiguous(undo, "Incomplete merge history"))
        })
        .collect()
}

#[derive(Default)]
pub(crate) struct DeliveryHistory<'a> {
    pub deliveries: Vec<(String, &'a GitCommitInfo)>,
    pub invalidated: BTreeMap<String, String>,
    pub withdrawn: BTreeMap<String, String>,
}

impl<'a> DeliveryHistory<'a> {
    pub fn analyze(commits: &'a [GitCommitInfo]) -> Result<Self, String> {
        let mut history = Self::default();
        let mut undos = Vec::new();
        for commit in commits {
            if is_revert(&commit.full_message) {
                undos.push(commit);
            } else if let Some(id) = super::task_id(&commit.full_message) {
                history.deliveries.push((id, commit));
            }
        }
        if undos.is_empty() {
            return Ok(history);
        }

        let graph: Graph = commits.iter().map(|c| (c.sha.as_str(), c)).collect();
        let mut cancelled = HashSet::new();
        let mut cutoffs = BTreeMap::new();
        // A revert of a revert cancels its effect before we reach its target.
        for undo in undos {
            if cancelled.contains(undo.sha.as_str()) {
                continue;
            }
            for target in targets(&graph, undo)? {
                if !cancelled.insert(target.sha.as_str()) {
                    return Err(ambiguous(undo, "Overlapping active reverts"));
                }
                if !is_revert(&target.full_message) {
                    if let Some(id) = super::task_id(&target.full_message) {
                        let latest = cutoffs.entry(id).or_insert(undo);
                        if !contains(&graph, &latest.sha, &undo.sha) {
                            return Err(ambiguous(undo, "Parallel reverts of the same task"));
                        }
                    }
                }
            }
        }

        // Do not fall back to an older delivery or verdict for the same task.
        // Only a descendant of the revert can replace a revoked proof.
        history.invalidated = cutoffs
            .iter()
            .map(|(id, undo)| (id.clone(), undo.sha.clone()))
            .collect();
        let mut kept = Vec::new();
        for (id, commit) in history.deliveries {
            if let Some(undo) = cutoffs.get(&id) {
                if contains(&graph, &undo.sha, &commit.sha) {
                    history
                        .withdrawn
                        .insert(commit.sha.clone(), undo.sha.clone());
                    continue;
                }
                if !contains(&graph, &commit.sha, &undo.sha) {
                    return Err(ambiguous(undo, &format!("Parallel delivery for {id}")));
                }
                history.invalidated.remove(&id);
            }
            kept.push((id, commit));
        }
        history.deliveries = kept;
        Ok(history)
    }
}

/// Repeated gate and dispatch checks need only task IDs and object IDs.
/// Keep one immutable tip, never the messages or a mutable branch name.
pub(crate) struct DeliveryIndex {
    root: PathBuf,
    sha: String,
    pub ids: BTreeSet<String>,
    pub trailers: BTreeMap<String, String>,
    pub invalidated: BTreeMap<String, String>,
    pub withdrawn: BTreeMap<String, String>,
}

impl DeliveryIndex {
    pub fn at(root: &Path, sha: &str) -> crate::Result<Arc<Self>> {
        static LAST: Mutex<Option<Arc<DeliveryIndex>>> = Mutex::new(None);
        if let Some(index) = LAST.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            if index.root == root && index.sha == sha {
                return Ok(Arc::clone(index));
            }
        }
        let commits = crate::git::history::read_commit_range_at(root, None, sha)?;
        let history = DeliveryHistory::analyze(&commits).map_err(MaccError::Validation)?;
        let mut trailers = BTreeMap::new();
        let mut ids = BTreeSet::new();
        for (id, commit) in history.deliveries {
            if crate::commit_message::task_trailers(&commit.full_message).any(|tag| tag == id) {
                trailers
                    .entry(id.clone())
                    .or_insert_with(|| commit.sha.clone());
            }
            ids.insert(id);
        }
        let index = Arc::new(Self {
            root: root.into(),
            sha: sha.into(),
            ids,
            trailers,
            invalidated: history.invalidated,
            withdrawn: history.withdrawn,
        });
        *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&index));
        Ok(index)
    }
}
