//! Reconstruct authority from the active checkpoint and current projection.
//! A pending intent is evidence of an interrupted write, never its approval.
use super::*;
use crate::coordinator::scoped_prd::publication::Publication;

pub(super) fn prepare(
    root: &Path,
    previous: &Checkpoint,
    current: &Checkpoint,
    payload: &Value,
    binding: &Value,
    reviewed: Option<&Value>,
    preview: bool,
) -> Result<(Publication, bool)> {
    let path = Path::new(&current.worktree);
    let source = &binding["authoritative_prd"];
    let pending =
        crate::project_ownership::read(&crate::ProjectPaths::from_root(path))?.scoped_write;
    let publication = if pending.as_ref().is_some_and(|intent| intent.dispatch) {
        // A dispatcher may have stopped while installing this exact projection.
        // Recreate its input from the active PRD, never a path from the intent.
        Publication::new(path, &current.task_id, payload, source, None, false)?
    } else {
        let receipt;
        let reviewed = if preview && pending.as_ref().is_some_and(|intent| intent.reviewed) {
            receipt =
                reviewed_contract::authorization(root, previous, current)?.ok_or_else(|| {
                    error("Interrupted scoped PRD publication no longer has current approval")
                })?;
            Some(&receipt)
        } else {
            reviewed
        };
        // Exclude the old local file digest: it legitimately changes at rename.
        // The inventory binds that preimage separately, including initial creation.
        let authority = json!({
            "checkpoint": previous.id,
            "claim": binding["owner"]["task_runtime"]["claim_id"],
            "fingerprint": fingerprint(current),
            "receipt": reviewed,
        });
        Publication::new(
            path,
            &current.task_id,
            payload,
            source,
            Some(&authority),
            reviewed.is_some(),
        )?
    };
    let interrupted = match publication.preview() {
        Ok(value) => value,
        Err(cause) => {
            // Preserve a more specific contract mismatch diagnosis if available.
            if preview && previous.source_hashes != current.source_hashes {
                reviewed_contract::authorization(root, previous, current)?;
            }
            return Err(cause);
        }
    };
    Ok((publication, interrupted))
}
