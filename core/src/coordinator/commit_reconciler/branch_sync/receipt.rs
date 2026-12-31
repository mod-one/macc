//! Bridge the Git ref update and the registry transaction. The integration
//! lock serializes writers, including recovery after a process interruption.
use super::*;
use crate::coordinator_storage::operator;
use std::fs;

const JOURNAL: &str = ".macc/state/sync-publication.json";
const PUBLISHED: &str = "sync_publication_sha";

#[derive(Serialize, Deserialize)]
pub(super) struct Receipt {
    reference: String,
    base: String,
    source: String,
    merge: String,
    revisions: BTreeMap<String, String>,
}

fn error(message: impl std::fmt::Display) -> MaccError {
    MaccError::Validation(format!("Sync publication receipt {JOURNAL}: {message}"))
}

pub(super) fn revision(registry: &TaskRegistry, id: &str) -> Result<String> {
    let task = registry
        .find_task(id)
        .ok_or_else(|| error(format!("missing task {id}")))?;
    operator::revision(task)
}

impl Receipt {
    pub(super) fn prepare(
        root: &Path,
        reference: &str,
        candidate: &Candidate,
        merge: &str,
        registry: &TaskRegistry,
    ) -> Result<Self> {
        let path = root.join(JOURNAL);
        if pending(root)? {
            return Err(error("pending publication must be recovered first"));
        }
        let receipt = Self {
            reference: reference.into(),
            base: candidate.base.clone(),
            source: candidate.head.clone(),
            merge: merge.into(),
            revisions: candidate
                .ids
                .iter()
                .map(|id| Ok((id.clone(), revision(registry, id)?)))
                .collect::<Result<_>>()?,
        };
        crate::atomic_write(
            &crate::ProjectPaths::from_root(root),
            &path,
            &serde_json::to_vec(&receipt).map_err(error)?,
        )?;
        Ok(receipt)
    }

    pub(super) fn finish(
        &self,
        root: &Path,
        reader: &CoordinatorReader,
        candidate: &Candidate,
    ) -> Result<TaskRegistry> {
        let registry = reader.edit_tasks(|live| self.apply(live, candidate)).map_err(|e| {
            error(format!(
                "{} published on {}, registry update pending. Inspect the affected tasks and retry 'macc coordinator sync': {e}",
                self.merge, self.reference
            ))
        })?;
        clear(root)?;
        Ok(registry)
    }

    fn apply(&self, live: &mut TaskRegistry, candidate: &Candidate) -> Result<TaskRegistry> {
        // Validate every delivery before applying any of them. A crash
        // after COMMIT but before unlink must not re-apply the transition.
        if self.revisions.keys().all(|id| {
            live.find_task(id).is_some_and(|task| {
                task.task_runtime
                    .extra
                    .get(PUBLISHED)
                    .and_then(|v| v.as_str())
                    == Some(&self.merge)
            })
        }) {
            return Ok(live.clone());
        }
        for (id, expected) in &self.revisions {
            if revision(live, id)? != *expected {
                return Err(error(format!(
                    "task {id} changed after authorization; retained its current state"
                )));
            }
        }
        let now = now_iso_coordinator();
        let report = candidate.report(live);
        apply_deliveries(live, &report, &now);
        for id in self.revisions.keys() {
            let task = live.find_task_mut(id).expect("revision checked");
            task.task_runtime
                .extra
                .insert(PUBLISHED.into(), self.merge.clone().into());
            operator::reconcile(live, id, &now)?;
        }
        Ok(live.clone())
    }
}

pub(super) fn pending(root: &Path) -> Result<bool> {
    root.join(JOURNAL).try_exists().map_err(error)
}

pub(super) fn clear(root: &Path) -> Result<()> {
    fs::remove_file(root.join(JOURNAL)).map_err(error)
}

pub(crate) fn recover_pending(
    root: &Path,
    branch: &git::LocalBranchTip,
    reader: &CoordinatorReader,
) -> Result<()> {
    let path = root.join(JOURNAL);
    if !pending(root)? {
        return Ok(());
    }
    let _guard = IntegrationWorktree::lock(root)?;
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(error(e)),
    };
    let receipt: Receipt = serde_json::from_slice(&bytes).map_err(error)?;
    let reference = branch.name.as_str();
    if receipt.reference != reference {
        return Err(error(format!(
            "pending publication on {}",
            receipt.reference
        )));
    }
    branch.verify(root)?;
    let tip = &branch.sha;
    if tip == &receipt.base {
        // Interrupted before Git moved the ref. Run normal authorization again.
        return clear(root);
    }
    if receipt.merge.len() != tip.len()
        || !receipt.merge.bytes().all(|b| b.is_ascii_hexdigit())
        || !git::merge_base_is_ancestor(root, &receipt.merge, tip)?
        || git::resolve_ref(root, &format!("{}^1", receipt.merge)).as_ref() != Some(&receipt.base)
        || git::resolve_ref(root, &format!("{}^2", receipt.merge)).as_ref() != Some(&receipt.source)
    {
        return Err(error(format!(
            "cannot verify merge {} on {reference}",
            receipt.merge
        )));
    }
    // Derive task evidence from immutable Git objects, even if the source
    // branch was subsequently deleted or moved.
    let candidate =
        Candidate::discover(root, String::new(), &receipt.base, receipt.source.clone())?
            .filter(|c| c.deliveries.keys().eq(receipt.revisions.keys()))
            .ok_or_else(|| error("published deliveries differ from the recorded tasks"))?;
    if tip != &receipt.merge {
        let history = DeliveryIndex::at(root, tip)?;
        if candidate
            .deliveries
            .values()
            .any(|(sha, _)| history.withdrawn.contains_key(sha))
        {
            return Err(error(
                "A pending delivery was reverted. Verify the publication before retrying sync",
            ));
        }
    }
    receipt.finish(root, reader, &candidate)?;
    tracing::info!(merge=%receipt.merge, "Recovered sync publication");
    Ok(())
}
