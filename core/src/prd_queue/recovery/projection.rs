//! Rebind an existing wake only across an exact, committed graph projection.
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct ProjectedWake {
    plan_id: String,
    graph_version: u64,
    source_digest: String,
}

pub(super) fn wake_lock(root: &Path) -> Result<AdvisoryLock> {
    AdvisoryLock::acquire(
        &root.join(".macc/state/decision-wake.lock"),
        Duration::from_secs(2),
        "decision wake projection",
    )
}

/// Called after writing the accepted source, before queue save and outbox ACK.
/// The queue equality and projected-version gates prevent premature restart if
/// a crash leaves only the ticket updated. A replay completes the same revision.
pub(crate) fn reconcile_projected_wake(
    root: &Path,
    plan: &decisions::Plan,
    previous: &Entry,
    projected: &Entry,
) -> Result<()> {
    let _lock = wake_lock(root)?;
    let Some(mut ticket) = Wake::load(root)? else {
        return Ok(()); // A cancelled/user-stopped wait must never be recreated.
    };
    if ticket.reference != plan.reference_branch || ticket.entry != *previous {
        return Ok(());
    }
    let Some(store) = decisions::Store::inspect_registered(root)? else {
        return Err(invalid(
            "Wake projection requires a registered decision plan",
        ));
    };
    let accepted = store.plan(&plan.id)?;
    if accepted.source != projected.path
        || previous.path != projected.path
        || accepted.reference_branch != plan.reference_branch
        || accepted.graph_version != plan.graph_version
        || accepted.source_digest != plan.source_digest
        || decisions::digest(&plan.graph) != accepted.source_digest
    {
        return Err(invalid(
            "Wake projection does not match the authorized plan revision",
        ));
    }
    for id in &ticket.decisions {
        if store.decision(id)?.plan_id != plan.id {
            return Ok(()); // A shared path/task ID is not a decision-plan identity.
        }
    }
    ticket.entry = projected.clone();
    ticket.projection = Some(ProjectedWake {
        plan_id: plan.id.clone(),
        graph_version: plan.graph_version,
        source_digest: plan.source_digest.clone(),
    });
    ticket.save_locked(&ProjectPaths::from_root(root))
}

pub(super) fn projection_acknowledged(root: &Path, ticket: &Wake) -> Result<bool> {
    let Some(store) = decisions::Store::inspect_registered(root)? else {
        return Ok(ticket.projection.is_none() && ticket.decisions.is_empty());
    };
    // A decision may already be resolved while its new graph is still in the
    // outbox. Even a legacy ticket must wait for that graph to be published.
    for id in &ticket.decisions {
        let decision = store.decision(id)?;
        let plan = store.plan(&decision.plan_id)?;
        if plan.source != ticket.entry.path
            || plan.reference_branch != ticket.reference
            || plan.projected_version != plan.graph_version
        {
            return Ok(false);
        }
    }
    let Some(binding) = &ticket.projection else {
        return Ok(true);
    };
    let plan = store.plan(&binding.plan_id)?;
    Ok(plan.source == ticket.entry.path
        && plan.reference_branch == ticket.reference
        && plan.graph_version == binding.graph_version
        && plan.projected_version == binding.graph_version
        && plan.source_digest == binding.source_digest)
}

#[cfg(test)]
mod tests;
