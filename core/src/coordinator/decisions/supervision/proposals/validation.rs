//! Scope, prerequisite and deferred-verification invariants for supervised effects.
use super::*;

pub(in crate::coordinator::decisions::supervision) fn validate_proposal(
    store: &Store,
    plan: &Plan,
    source: &Decision,
    proposal: &SupervisorResponseProposal,
) -> crate::Result<()> {
    use SupervisorResponseAction::*;
    let action = proposal.action;
    let recovery = action.retains_block() && action != KeepBlocked;
    if recovery || proposal.verification.is_some() || proposal.classification.is_some() {
        if !action.retains_block()
            || source.request.kind != "intervention"
            || source.request.intervention.is_none()
            || proposal.clarification.is_some()
        {
            return Err(error("Native recovery requires an unresolved intervention"));
        }
        if matches!(action, RecheckCondition | RequestResume | RequestCorrection)
            || (action == ReclassifyBlocker
                && proposal.verification.is_none()
                && proposal.classification.is_some_and(|c| {
                    c.verification
                        == crate::coordinator::resume_check::VerificationMethod::Automatic
                }))
        {
            let registry = registry_for_plan(&store.root, plan)?;
            let task = registry
                .find_task(&source.request.task_id)
                .ok_or_else(|| error("No retained task to replay"))?;
            if !task.task_runtime.resume_checks.iter().any(|r| {
                r.category == crate::coordinator::resume_check::Category::TechnicalCondition
                    && source
                        .request
                        .intervention
                        .as_ref()
                        .is_some_and(|i| i.expected_result == r.criterion)
            }) {
                return Err(error(
                    "No technical check for this condition. Propose a resume check first",
                ));
            }
            if action == RequestCorrection
                && crate::coordinator::retained_reconciliation::retained_phase(task) != "fix"
            {
                return Err(error("No retained correction authorized by a review"));
            }
        }
        if action == ProposeResumeCheck && proposal.verification.is_none() {
            return Err(error("A new resume check requires a verification program"));
        }
        if action == ReclassifyBlocker && proposal.classification.is_none() {
            return Err(error(
                "Reclassification requires both resolution and verification",
            ));
        }
        if let Some(check) = &proposal.verification {
            if !matches!(action, KeepBlocked | ProposeResumeCheck | ReclassifyBlocker) {
                return Err(error("A replay request cannot replace the verifier"));
            }
            check.validate()?;
        }
        if let Some(classification) = proposal.classification {
            use crate::coordinator::resume_check::{Category, VerificationMethod};
            if !matches!(action, KeepBlocked | ProposeResumeCheck | ReclassifyBlocker) {
                return Err(error("A replay request cannot reclassify the intervention"));
            }
            classification.validate(
                if proposal.verification.is_some()
                    || classification.verification == VerificationMethod::Automatic
                {
                    Category::TechnicalCondition
                } else {
                    Category::ExternalAction
                },
            )?;
        }
    }
    let protected = matches!(
        source.request.kind.as_str(),
        "intervention" | "approval" | "authorization"
    );
    let violations = [
        (proposal.interpretation.trim().is_empty(), "A proposal requires an interpretation"),
        (proposal.action == Replan && proposal.patch.is_none(), "Replanning requires a typed versioned patch"),
        (proposal.patch.is_some() && source.resolution.as_ref().is_some_and(|r| r.effects == "no_graph_change"),
            "The recorded response prohibits graph changes"),
        (proposal.action != Replan && (proposal.patch.is_some() || !proposal.deferred_verifications.is_empty()),
            "Only a governed replan can defer verification"),
        ((action.retains_block() || action == Clarify) && proposal.configuration.is_some(),
            "Clarification and recovery cannot modify configuration"),
        (proposal.action == Context && protected, "Context is not evidence or approval; keep blocked or replan"),
        (matches!(source.request.kind.as_str(), "approval" | "authorization") && !matches!(proposal.action, KeepBlocked | Clarify),
            "A custom response cannot resolve approval or authorization, including through a replan"),
        (proposal.action == Clarify && proposal.clarification.as_ref().is_none_or(|s| s.trim().is_empty()),
            "Clarification requires an indispensable question"),
    ];
    for (invalid, message) in violations {
        if invalid {
            return Err(error(message));
        }
    }
    let Some(patch) = &proposal.patch else {
        return Ok(());
    };
    if patch.decision_refs.contains(&source.id) || patch.operations.iter().any(|op|
        matches!(op, Operation::BindDecision { decision_id, .. } if decision_id == &source.id)) {
        return Err(error("The awaiting-supervisor parent cannot be bound as resolved authority"));
    }
    if !patch.metadata_changes.is_empty() {
        return Err(error("Supervisor cannot replace plan governance metadata"));
    }
    let mut ids = std::collections::BTreeSet::new();
    let in_scope = |id: &str| store.decision_applies(plan, source, id);
    for deferred in &proposal.deferred_verifications {
        if !in_scope(&deferred.source_task_id)? {
            return Err(error(
                "Deferred verification source is outside the response scope",
            ));
        }
        let original = graph::task(&plan.graph, &deferred.source_task_id)?;
        if !ids.insert(&deferred.task_id) || deferred.criteria.is_empty() {
            return Err(error(
                "Deferred verification must name unique tasks and exact criteria",
            ));
        }
        let new = patch
            .operations
            .iter()
            .find_map(|op| match op {
                Operation::AddTask { task } if task["id"] == deferred.task_id => Some(task),
                _ => None,
            })
            .ok_or_else(|| {
                error("Each deferred verification must be a new named task in the patch")
            })?;
        if new["category"] != "verification"
            || !deferred.criteria.iter().all(|criterion| {
                !criterion.trim().is_empty()
                    && contains_exact(original, criterion)
                    && new["acceptance_criteria"]
                        .as_array()
                        .is_some_and(|a| a.contains(&json!(criterion)))
            })
        {
            return Err(error("Deferred verification must retain the source's exact criteria as unverified acceptance criteria"));
        }
        // A dependency on the implementation is not evidence that an unavailable
        // environment is now available. The scheduler needs a separate gate.
        let block = new.get("blocked_on_external").ok_or_else(|| {
            error(format!(
                "Deferred verification '{}' has no structured resumption condition. Propose a reviewed repair adding blocked_on_external with the actual reason and clears_when; do not infer availability or mark the obligation delivered",
                deferred.task_id
            ))
        })?;
        let parsed: crate::coordinator::model::ExternalTaskBlock =
            serde_json::from_value(block.clone()).map_err(|e| {
                error(format!(
                    "Deferred verification '{}' has an invalid external condition: {e}",
                    deferred.task_id
                ))
            })?;
        parsed.validate()?;
        if parsed.source != crate::coordinator::model::ExternalBlockSource::Prd
            || block.as_object().is_none_or(|o| {
                o.keys().any(|key| {
                    !matches!(
                        key.as_str(),
                        "reason" | "clears_when" | "tracking_id" | "source"
                    )
                })
            })
        {
            return Err(error("Deferred verification must declare a PRD prerequisite, not fabricated evidence, clearance or operator authority"));
        }
    }
    for op in &patch.operations {
        let target = match op {
            Operation::AddTask { .. } => None,
            Operation::UpdateTask { task_id, .. }
            | Operation::AddDependency { task_id, .. }
            | Operation::RemoveDependency { task_id, .. }
            | Operation::DisableTask { task_id }
            | Operation::SupersedeTask { task_id, .. }
            | Operation::BindDecision { task_id, .. } => Some(task_id),
        };
        if let Some(target) = target {
            if !in_scope(target)? {
                return Err(error("Supervisor patch changes an unrelated task"));
            }
        }
        match op {
            Operation::AddTask { task } => {
                let parent_id = proposal
                    .deferred_verifications
                    .iter()
                    .find(|d| task["id"] == d.task_id)
                    .map(|d| d.source_task_id.as_str())
                    .or_else(|| task["source_task_id"].as_str())
                    .unwrap_or(&source.request.task_id);
                if !in_scope(parent_id)? {
                    return Err(error("New task source is outside the response scope"));
                }
                let parent = graph::task(&plan.graph, parent_id)?;
                if parent.get("change_scope").is_some()
                    && task.get("change_scope") != parent.get("change_scope")
                    || !source.request.affected_paths.is_empty()
                        && task.pointer("/change_scope/allowed_paths")
                            != Some(&json!(source.request.affected_paths))
                {
                    return Err(error(
                        "New tasks must retain the exact authorized path boundary",
                    ));
                }
                if task
                    .as_object()
                    .is_none_or(|o| o.keys().any(|k| forbidden_task_field(k)))
                {
                    return Err(error("New verification work cannot manufacture execution history or gate authority"));
                }
            }
            Operation::UpdateTask { task_id, changes } => {
                let original = graph::task(&plan.graph, task_id)?;
                if original.get("gate").is_some()
                    || changes.keys().any(|k| {
                        forbidden_task_field(k)
                            || matches!(k.as_str(), "dependencies" | "change_scope")
                    })
                {
                    return Err(error(
                        "Supervisor cannot rewrite execution history or approval gates",
                    ));
                }
                if let Some(criteria) = changes.get("acceptance_criteria") {
                    for criterion in original["acceptance_criteria"]
                        .as_array()
                        .into_iter()
                        .flatten()
                    {
                        if !criteria.as_array().is_some_and(|a| a.contains(criterion))
                            && !proposal.deferred_verifications.iter().any(|d| {
                                d.source_task_id == *task_id
                                    && d.criteria.iter().any(|c| criterion == c)
                            })
                        {
                            return Err(error("Removed acceptance criteria require an explicit deferred verification"));
                        }
                    }
                }
            }
            Operation::DisableTask { .. } | Operation::SupersedeTask { .. } => {
                return Err(error(
                    "Supervisor replans must retain existing obligations, not retire their tasks",
                ))
            }
            Operation::RemoveDependency {
                task_id,
                depends_on,
            } if graph::task(&plan.graph, task_id)?.get("gate").is_some()
                || graph::task(&plan.graph, depends_on)?.get("gate").is_some() =>
            {
                return Err(error("Supervisor cannot remove a required gate dependency"));
            }
            _ => {}
        }
    }
    Ok(())
}

fn contains_exact(value: &Value, text: &str) -> bool {
    match value {
        Value::String(s) => s == text,
        Value::Array(a) => a.iter().any(|v| contains_exact(v, text)),
        Value::Object(o) => o.values().any(|v| contains_exact(v, text)),
        _ => false,
    }
}

fn forbidden_task_field(key: &str) -> bool {
    const FORBIDDEN: &str = "state passes task_runtime worktree task_worktree coordinator decision_disposition replacement_task_id decision_refs gate governance_ref verdict workflow_state completed_at";
    FORBIDDEN.split_whitespace().any(|field| field == key)
}
