//! A published decision may authorize a precise contract transition, not worker edits.
pub(super) use super::super::graph::contract_digest;
use super::*;
use std::path::Path;

mod native;
mod publication;

pub(crate) struct ReviewedCheckpointTransition {
    pub before_graph: Value,
    pub after_graph: Value,
    pub receipt: Value,
}

/// No receipt is inferred from free text or merely committed PRD changes.
/// Each material transition needs its own still-valid receipt.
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
    if after["plan_id"] != plan_id || after["graph_version"].as_u64().is_none_or(|n| n <= version) {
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
    let old_graph = historical_graph(&store, plan_id, version)?;
    if before["contract_digest"] != contract_digest(&old_graph, task)?
        || after["contract_digest"] != contract_digest(&plan.graph, task)?
    {
        return Ok(None);
    }
    let mut previous = old_graph.clone();
    let mut receipts = Vec::new();
    let mut material = None;
    for number in version + 1..=plan.graph_version {
        let step = historical_step(&store, &plan, number)?;
        let changed = !graph::same_scope(&previous, &step.graph, task)?;
        let Some(receipt) = publication::verify(&store, &step, changed.then_some(task), &p)? else {
            return Ok(None);
        };
        if changed {
            material = Some(receipt.clone());
        }
        receipts.push(receipt);
        previous = step.graph;
    }
    if previous != plan.graph {
        return Ok(None);
    }
    let Some(mut receipt) = material else {
        return Ok(None);
    };
    if receipts.len() > 1 {
        receipt["verified_steps"] = json!(receipts);
        receipt["through_graph_version"] = json!(plan.graph_version);
    }
    Ok(Some(ReviewedCheckpointTransition {
        before_graph: old_graph,
        after_graph: plan.graph,
        receipt,
    }))
}

pub(super) fn unchanged_since(
    store: &Store,
    plan: &Plan,
    version: u64,
    task: &str,
) -> crate::Result<bool> {
    unchanged_between(store, plan, version, plan.graph_version, task)
}

fn historical_step(store: &Store, plan: &Plan, number: u64) -> crate::Result<Plan> {
    let graph = historical_graph(store, &plan.id, number)?;
    Ok(Plan {
        graph_version: number,
        graph,
        ..plan.clone()
    })
}

fn unchanged_between(
    store: &Store,
    plan: &Plan,
    start: u64,
    end: u64,
    task: &str,
) -> crate::Result<bool> {
    if start > end || end > plan.graph_version || start == 0 {
        return Ok(false);
    }
    if start == end {
        return Ok(true);
    }
    let p = policy(&store.root)?;
    let original = historical_graph(store, &plan.id, start)?;
    for number in start + 1..=end {
        let step = historical_step(store, plan, number)?;
        if !graph::same_scope(&original, &step.graph, task)?
            || publication::verify(store, &step, None, &p)?.is_none()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn valid_owner_answer(d: &Decision, p: &Policy) -> bool {
    d.status == "resolved"
        && !publication::expired(d)
        && d.resolution.as_ref().is_some_and(|r| {
            r.origin.starts_with("human")
                && matches!(r.outcome.as_str(), "" | "answer")
                && !r.advisory
                && r.conditions.is_empty()
                && r.policy_digest == digest(p)
        })
}

/// A published owner response binds one exact transition. Later steps may
/// preserve that authority, never extend it to another material change.
pub(super) fn owner_publication(
    store: &Store,
    plan: &Plan,
    job: &SupervisedResponse,
    p: &Policy,
) -> crate::Result<bool> {
    let task = &job.original.request.task_id;
    let Some(patch) = job
        .proposal
        .as_ref()
        .and_then(|proposal| proposal.patch.as_ref())
    else {
        return Ok(false);
    };
    let base = patch.base_graph_version;
    if base >= plan.graph_version
        || plan.projected_version != plan.graph_version
        || !unchanged_since(store, plan, base + 1, task)?
    {
        return Ok(false);
    }
    let step = historical_step(store, plan, base + 1)?;
    Ok(publication::verify(store, &step, Some(task), p)?
        .is_some_and(|receipt| receipt["response_id"] == job.id))
}

fn step_receipt(
    store: &Store,
    plan: &Plan,
    task: Option<&str>,
    p: &Policy,
) -> crate::Result<Option<Value>> {
    let version = plan.graph_version - 1;
    let plan_id = plan.id.as_str();
    for job in store.response_jobs(Some(plan_id), false)? {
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
            || !store.decision_applies(
                plan,
                &store.supervisor_response_subject(&job)?,
                task.unwrap_or(&job.original.request.task_id),
            )?
        {
            continue;
        }
        let parent = store.decision(&job.decision_id)?;
        // A project directive's aggregate may still be waiting on another PRD.
        // This plan's exact approved publication is independent of that aggregate.
        let project_response = store.check_project_instruction_response(&job)?;
        if parent.request != job.original.request
            || publication::expired(&parent)
            || (parent.is_owner_question() && !valid_owner_answer(&parent, p))
            || matches!(parent.request.kind.as_str(), "approval" | "authorization")
            || (!project_response
                && (parent.status != "resolved"
                    || parent.version != job.answer_version + 1
                    || parent.resolution != job.original.resolution))
        {
            continue;
        }
        if parent.is_owner_question() {
            let owner = &parent.request.task_id;
            let Some(start) = store.question_version(&parent)? else {
                continue;
            };
            let old = historical_graph(store, plan_id, version)?;
            if !unchanged_between(store, plan, start, version, owner)?
                || !graph::task(&old, owner)
                    .is_ok_and(|node| parent.subject_digest == digest(&task_contract(node)))
            {
                continue;
            }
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
        if publication::expired(&child)
            || child.status != "resolved"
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
        store.verify_human_binding(&parent, p)?;
        store.verify_human_binding(&child, p)?;
        if !exact_operation(store, plan, patch)? {
            continue;
        }
        let receipt = json!({"response_id":job.id,"decision_id":child.id,"decision_version":child.version,
                "plan_id":plan_id,"base_graph_version":version,"graph_version":plan.graph_version,
                "patch_digest":digest(patch),"task_id":task.unwrap_or(&parent.request.task_id)});
        return Ok(Some(receipt));
    }
    native::receipt(store, plan, task, p)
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

pub(super) fn historical_graph(store: &Store, plan: &str, version: u64) -> crate::Result<Value> {
    let raw: Option<String> = sql(store
        .db
        .query_row(
            "SELECT payload FROM events WHERE plan_id=?1 AND
          ((kind='plan.imported' AND json_extract(payload,'$.graph_version')=?2)
          OR (kind='graph.patch.committed' AND json_extract(payload,'$.version')=?2))
          ORDER BY seq DESC LIMIT 1",
            rusqlite::params![plan, version],
            |r| r.get(0),
        )
        .optional())?;
    let raw =
        raw.ok_or_else(|| error("Reviewed checkpoint transition has no exact historical graph"))?;
    let mut entry: Value = decode(&raw)?;
    Ok(entry["graph"].take())
}
