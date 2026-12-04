//! A published decision may authorize a precise contract transition, not worker edits.
use super::*;
use std::path::Path;

mod native;

pub(crate) struct ReviewedCheckpointTransition {
    pub before_graph: Value,
    pub after_graph: Value,
    pub receipt: Value,
}

/// No receipt is inferred from free text or merely committed PRD changes.
/// Only one exact graph revision is reconciled; multiple revisions require review,
/// not an automatic merge of historical approvals.
pub(crate) fn reviewed_checkpoint_transition(
    root: &Path,
    task: &str,
    before: &Value,
    after: &Value,
) -> crate::Result<Option<ReviewedCheckpointTransition>> {
    let p = policy(root)?;
    if !p.enabled {
        return Ok(None);
    }
    let Some(plan_id) = before["plan_id"].as_str() else {
        return Ok(None);
    };
    let Some(version) = before["graph_version"].as_u64() else {
        return Ok(None);
    };
    if after["plan_id"] != plan_id || after["graph_version"].as_u64() != version.checked_add(1) {
        return Ok(None);
    }
    let Some(store) = Store::inspect_registered(root)? else {
        return Ok(None);
    };
    store.verify()?;
    let plan = store.plan(plan_id)?;
    if after["graph_version"].as_u64() != Some(plan.graph_version)
        || plan.projected_version != plan.graph_version
        || store.projection_diff(root, &plan)?["changed"] == true
    {
        return Ok(None);
    }
    for job in store.supervisor_responses()? {
        if job.plan_id != plan_id
            || job.status != "applied"
            || job.applied_at.is_none()
            || job.acknowledged_at.is_none()
            || job.delivered_at.is_none()
            || job.policy_digest != digest(&p)
        {
            continue;
        }
        let Some(proposal) = &job.proposal else {
            continue;
        };
        let Some(patch) = &proposal.patch else {
            continue;
        };
        if proposal.action != SupervisorResponseAction::Replan
            || patch.plan_id != plan_id
            || patch.base_graph_version != version
            || !patch.metadata_changes.is_empty()
            || job.context_digest.as_deref() != Some(proposal.acknowledgement.as_str())
            || !store.decision_applies(&plan, &store.supervisor_response_subject(&job)?, task)?
        {
            continue;
        }
        let parent = store.decision(&job.decision_id)?;
        // A project directive's aggregate may still be waiting on another PRD.
        // This plan's exact approved publication is independent of that aggregate.
        let project_response = store.check_project_instruction_response(&job)?;
        if matches!(parent.request.kind.as_str(), "approval" | "authorization")
            || (!project_response
                && (parent.status != "resolved"
                    || parent.version != job.answer_version + 1
                    || parent.resolution != job.original.resolution))
        {
            continue;
        }
        let Some(child_id) = &job.proposal_decision_id else {
            continue;
        };
        let child = store.decision(child_id)?;
        let application: Option<String> = sql(store
            .db
            .query_row(
                "SELECT value FROM metadata WHERE key=?1",
                [format!("supervisor-application:{}", job.id)],
                |r| r.get(0),
            )
            .optional())?;
        let Some(application) = application else {
            continue;
        };
        let application: Value = decode(&application)?;
        let Some(approval_version) = application["version"].as_u64() else {
            continue;
        };
        if child.status != "resolved"
            || child.plan_id != plan_id
            || child.requester_origin != "supervisor_reconciliation"
            || child.request.topic.as_deref() != Some(format!("{PREFIX}{}", job.id).as_str())
            || application["request_digest"] != digest(&child.request)
            || child.request.patch_for(Some("apply")) != Some(patch)
        {
            continue;
        }
        let authorized = child.resolution.as_ref().is_some_and(|r| {
            !r.advisory
                && r.conditions.is_empty()
                && r.selected_option_id.as_deref() == Some("apply")
                && matches!(r.outcome.as_str(), "" | "answer")
                && r.policy_digest == job.policy_digest
                && if r.origin.starts_with("human") {
                    r.response_mode == Some(AnswerMode::Structured)
                        && r.patch_applied
                        && r.answered_version == Some(approval_version)
                        && child.version == approval_version + 1
                } else {
                    r.origin == "delegated_autonomous" && child.version == approval_version
                }
        });
        if !authorized {
            continue;
        }
        store.verify_human_binding(&child, &p)?;
        if !exact_operation(&store, &plan, patch)? {
            continue;
        }
        let receipt = json!({"response_id":job.id,"decision_id":child.id,"decision_version":child.version,
                "plan_id":plan_id,"base_graph_version":version,"graph_version":plan.graph_version,
                "patch_digest":digest(patch),"task_id":task});
        return transition(&store, plan, task, before, after, receipt);
    }
    let Some(receipt) = native::receipt(&store, &plan, task, &p)? else {
        return Ok(None);
    };
    transition(&store, plan, task, before, after, receipt)
}

fn exact_operation(store: &Store, plan: &Plan, patch: &Patch) -> crate::Result<bool> {
    let raw: Option<String> = sql(store
        .db
        .query_row(
            "SELECT payload FROM operations WHERE plan_id=?1 AND key=?2",
            rusqlite::params![plan.id, patch.idempotency_key],
            |r| r.get(0),
        )
        .optional())?;
    let Some(raw) = raw else {
        return Ok(false);
    };
    let committed: Value = decode(&raw)?;
    Ok(committed["fingerprint"] == digest(patch) && committed["version"] == plan.graph_version)
}

fn transition(
    store: &Store,
    plan: Plan,
    task: &str,
    before: &Value,
    after: &Value,
    receipt: Value,
) -> crate::Result<Option<ReviewedCheckpointTransition>> {
    let old_graph = historical_graph(store, &plan.id, plan.graph_version - 1)?;
    if before["contract_digest"] != contract_digest(&old_graph, task)?
        || after["contract_digest"] != contract_digest(&plan.graph, task)?
    {
        return Ok(None);
    }
    Ok(Some(ReviewedCheckpointTransition {
        before_graph: old_graph,
        after_graph: plan.graph,
        receipt,
    }))
}

fn historical_graph(store: &Store, plan: &str, version: u64) -> crate::Result<Value> {
    let mut statement = sql(store.db.prepare(
        "SELECT kind,payload FROM events WHERE plan_id=?1 AND kind IN ('plan.imported','graph.patch.committed') ORDER BY seq DESC"
    ))?;
    let rows = sql(statement.query_map([plan], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    }))?;
    for row in rows {
        let (kind, raw) = sql(row)?;
        let value: Value = decode(&raw)?;
        let key = if kind == "plan.imported" {
            "graph_version"
        } else {
            "version"
        };
        if value[key].as_u64() == Some(version) {
            return Ok(value["graph"].clone());
        }
    }
    Err(error(
        "Reviewed checkpoint transition has no exact historical graph",
    ))
}

// Match the native context's transitive contract binding, without treating a
// historical unresolved decision as current implementation authority.
pub(super) fn contract_digest(graph: &Value, task: &str) -> crate::Result<String> {
    use super::super::graph;
    let node = graph::task(graph, task)?;
    let mut dependencies = BTreeMap::new();
    let mut pending = node["dependencies"].as_array().cloned().unwrap_or_default();
    while let Some(id) = pending.pop() {
        let Some(id) = id.as_str() else {
            continue;
        };
        if dependencies.contains_key(id) {
            continue;
        }
        if let Ok(dependency) = graph::task(graph, id) {
            dependencies.insert(id.to_owned(), graph::contract(dependency));
            pending.extend(
                dependency["dependencies"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
            );
        }
    }
    Ok(if dependencies.is_empty() {
        digest(&graph::contract(node))
    } else {
        digest(&json!([graph::contract(node), dependencies]))
    })
}
