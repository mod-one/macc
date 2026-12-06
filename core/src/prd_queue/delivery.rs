//! Finishing a queue entry and satisfying a dependency are different contracts.
use super::*;
use crate::coordinator::model::{Task, TaskRegistry};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

pub(super) fn finished(task: &Task) -> bool {
    task.satisfies_dependants()
        || (task.state == "abandoned"
            && matches!(
                task.extra
                    .get("decision_disposition")
                    .and_then(Value::as_str),
                Some("disabled" | "superseded")
            )
            && task.task_runtime.extra.get("decision_quarantine") == Some(&Value::Bool(true))
            && !task.has_worktree_attached()
            && task
                .task_runtime
                .status
                .as_deref()
                .is_none_or(|status| status == "idle")
            && task.task_runtime.pid.is_none()
            && task.task_runtime.merge_result_pending != Some(true))
}

pub(super) fn unfinished_outside<'a>(registry: &'a TaskRegistry, entry: &Entry) -> Vec<&'a str> {
    registry
        .tasks
        .iter()
        .filter(|t| {
            !entry.task_ids.contains(&t.id)
                && !finished(t)
                && (t.state != "todo"
                    || t.has_worktree_attached()
                    || t.task_runtime.pid.is_some()
                    || t.task_runtime.merge_result_pending == Some(true))
        })
        .map(|t| t.id.as_str())
        .collect()
}

/// A cursor records traversal, not delivery. Also remove stale Git/legacy credit.
pub(super) fn archived_credit(
    root: &Path,
    index: usize,
    entry: &Entry,
    delivered: &mut BTreeSet<String>,
    waiting: &mut BTreeSet<String>,
) -> Result<bool> {
    let path = root.join(format!(".macc/state/prd-queue-completed-{index}.json"));
    let proof = match std::fs::read(&path) {
        Ok(raw) => Some(delivered_ids(&path, &raw)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(source) => {
            return Err(MaccError::Io {
                path: path.display().to_string(),
                action: "read PRD delivery evidence".into(),
                source,
            })
        }
    };
    for id in &entry.task_ids {
        if proof.as_ref().is_some_and(|ids| ids.contains(id)) {
            delivered.insert(id.clone());
            waiting.remove(id);
        } else {
            delivered.remove(id);
            waiting.insert(id.clone());
        }
    }
    Ok(proof.is_some())
}

// Sync runs every cycle. Cache only the small set of delivered IDs, not every
// archived registry. Hash the bytes so replacement or corruption cannot reuse stale proof.
fn delivered_ids(path: &Path, raw: &[u8]) -> Result<Arc<BTreeSet<String>>> {
    type Receipts = HashMap<[u8; 32], Arc<BTreeSet<String>>>;
    static CACHE: OnceLock<Mutex<Receipts>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let digest: [u8; 32] = Sha256::digest(raw).into();
    if let Some(ids) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&digest)
        .cloned()
    {
        return Ok(ids);
    }
    let proof: TaskRegistry = serde_json::from_slice(raw)
        .map_err(|e| invalid(format!("Invalid delivery evidence {}: {e}", path.display())))?;
    let ids = Arc::new(
        proof
            .tasks
            .into_iter()
            .filter(Task::satisfies_dependants)
            .map(|task| task.id)
            .collect(),
    );
    let mut receipts = cache.lock().unwrap_or_else(|e| e.into_inner());
    if receipts.len() >= 256 {
        receipts.clear();
    }
    receipts.insert(digest, Arc::clone(&ids));
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replacing_an_archive_never_reuses_its_old_delivery_credit() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let dir = root.join(".macc/state");
        std::fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("prd-queue-completed-0.json");
        let entry = Entry {
            path: "old.json".into(),
            fingerprint: String::new(),
            task_ids: vec!["A".into()],
        };
        let (mut delivered, mut waiting) = (BTreeSet::new(), BTreeSet::new());
        for (state, accepted) in [("merged", true), ("abandoned", false)] {
            std::fs::write(
                &archive,
                json!({"tasks":[{"id":"A","state":state}]}).to_string(),
            )
            .unwrap();
            assert!(archived_credit(root, 0, &entry, &mut delivered, &mut waiting).unwrap());
            assert_eq!(delivered.contains("A"), accepted);
            assert_eq!(waiting.contains("A"), !accepted);
        }
        std::fs::write(&archive, "invalid").unwrap();
        assert!(archived_credit(root, 0, &entry, &mut delivered, &mut waiting).is_err());
    }

    #[test]
    fn only_a_reviewed_retirement_without_retained_work_finishes_an_entry() {
        let next = Entry {
            path: "cloud.json".into(),
            fingerprint: String::new(),
            task_ids: vec!["CLOUD".into()],
        };
        let retired = json!({"id":"WINDOWS","state":"abandoned","decision_disposition":"disabled",
            "task_runtime":{"decision_quarantine":true}});
        for (field, value, allowed) in [
            ("decision_disposition", json!("superseded"), true),
            ("decision_disposition", Value::Null, false),
            ("state", json!("blocked"), false),
            ("worktree", json!({"branch":"ai/retained"}), false),
            (
                "task_runtime",
                json!({"decision_quarantine":true,"pid":123}),
                false,
            ),
            (
                "task_runtime",
                json!({"decision_quarantine":true,"merge_result_pending":true}),
                false,
            ),
            ("task_runtime", json!({}), false),
            (
                "task_runtime",
                json!({"decision_quarantine":true,"status":"dispatched"}),
                false,
            ),
        ] {
            let mut row = retired.clone();
            row[field] = value;
            let registry = TaskRegistry::from_value(&json!({"tasks":[row]})).unwrap();
            assert_eq!(finished(&registry.tasks[0]), allowed, "{field}");
            assert_eq!(
                super::super::transition_safety::target(&registry, &next).is_ok(),
                allowed,
                "{field}"
            );
            assert!(!registry.tasks[0].satisfies_dependants());
        }
    }
}
