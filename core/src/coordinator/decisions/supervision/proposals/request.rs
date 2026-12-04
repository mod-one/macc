//! Build consequence requests while preserving the original governance scope.
use super::*;

pub(super) fn proposal_request(
    store: &Store,
    job: &SupervisedResponse,
    proposal: &SupervisorResponseProposal,
) -> crate::Result<Request> {
    let clarify = proposal.action == SupervisorResponseAction::Clarify;
    let subject = store.supervisor_response_subject(job)?;
    let mut affected = subject.request.affected_tasks.clone();
    if !affected.contains(&subject.request.task_id) {
        affected.push(subject.request.task_id.clone());
    }
    // Targets become published scope only after the native proposal guard validates them.
    for operation in proposal.patch.iter().flat_map(|patch| &patch.operations) {
        let target = match operation {
            Operation::AddTask { task } => task["id"].as_str(),
            Operation::UpdateTask { task_id, .. }
            | Operation::AddDependency { task_id, .. }
            | Operation::RemoveDependency { task_id, .. }
            | Operation::DisableTask { task_id }
            | Operation::SupersedeTask { task_id, .. }
            | Operation::BindDecision { task_id, .. } => Some(task_id.as_str()),
        };
        if let Some(target) = target {
            if !affected.iter().any(|id| id == target) {
                affected.push(target.into());
            }
        }
    }
    let inherited_risk = job.original.effective_risk.max(job.original.request.risk);
    let risk = if proposal.patch.is_some() || proposal.configuration.is_some() {
        inherited_risk.max(Risk::High)
    } else {
        inherited_risk
    };
    let mut request = serde_json::from_value(json!({
        "idempotency_key":format!("{PREFIX}{}", job.id), "topic":format!("{PREFIX}{}", job.id),
        "task_id":subject.request.task_id, "affected_tasks":affected,
        "scope":subject.request.scope, "requirement_refs":subject.request.requirement_refs,
        "affected_paths":subject.request.affected_paths, "impact":subject.request.impact,
        "kind":if clarify { "clarification" } else { "decision" },
        "question":if clarify { proposal.clarification.clone().unwrap_or_default() } else { "Apply these proposed changes?".into() },
        "context":encode(&json!({"source_decision":{"id":job.original.id,"version":job.original.version},"original_request":job.original.request,"original_response":job.original.resolution,"proposal":proposal}))?,
        "investigated":["Exact delivered response, current task contract and retained work acknowledged"],
        "recommendation":proposal.interpretation, "risk":risk,
        "options":if clarify { json!([]) } else { json!([{"id":"apply","label":"Apply proposed changes","proposed_patch":proposal.patch,"consequences":[proposal.interpretation]}]) },
        "recommended_option_id":if clarify { None } else { Some("apply") },
        "missing_facts":if clarify { vec![proposal.clarification.clone().unwrap_or_default()] } else { Vec::new() }
    })).map_err(|e| error(e.to_string()))?;
    store.triage(
        &store.plan(&job.plan_id)?,
        &mut request,
        &policy(&store.root)?,
    )?;
    Ok(request)
}
