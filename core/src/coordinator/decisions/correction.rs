//! Reuse a negative native receipt from before the protocol repair existed.
//! An objection can authorize a fix only. Publication still needs an independent
//! verdict on the corrected commit and the original review counter is retained.
use super::*;
use crate::coordinator::{engine, model::Task, WorkflowState};
use serde_json::json;
use std::path::Path;

pub(crate) fn recover_objection(root: &Path, task: &mut Task) -> crate::Result<bool> {
    let rt = &task.task_runtime;
    if !rt.review_needs_verdict()
        || rt.reserved_review_attempts() != 0
        || rt.pid.is_some()
        || !task.has_worktree_attached()
        || task.gate.is_some()
        || task.blocked_on_external.is_some()
        || rt.extra.contains_key("diagnostic_delivery")
        || rt
            .resume_checks
            .iter()
            .any(|r| r.category != crate::coordinator::resume_check::Category::ReviewCorrection)
        || rt.unmet_preconditions.len() > 1
        || rt.reviews_used() <= rt.review_cycles.unwrap_or_default()
    {
        return Ok(false);
    }
    let Some(block) = review_compliance_for_task(root, task)? else {
        return Ok(false);
    };
    if block.needs_human_review() || pending_for_task(root, &task.id)?.is_some() {
        return Ok(false);
    }
    let store = Store::open(root)?;
    let context = store.read_context(&block.plan_id, &block.attempt_id, "review")?;
    let Some(mut receipt) = store.review_receipt(&block.plan_id, &block.attempt_id)? else {
        return Ok(false);
    };
    if !receipt.acknowledged
        || receipt.context_digest != block.context_digest
        || receipt.completion_status != "compliance_failed"
    {
        return Ok(false);
    }
    if receipt
        .verification_error
        .as_deref()
        .is_some_and(|e| e.contains("Invalid or duplicate decision identifiers"))
    {
        return Ok(false);
    }
    let repair = context::protocol::repair(&context.bindings, &mut receipt.compliance, false, true);
    if repair.as_ref().is_some_and(|v| v["repaired"].is_null()) {
        return Ok(false);
    }
    let mut findings = Vec::new();
    for b in context
        .bindings
        .iter()
        .filter(|b| !b.resolution.as_ref().is_some_and(|r| r.advisory))
    {
        let Some(c) = receipt.compliance.get(&b.id) else {
            return Ok(false);
        };
        match c.status.as_str() {
            "pass" => {}
            "fail" if !matches!(b.request.kind.as_str(), "intervention" | "authorization") => {
                findings.push(ComplianceFinding::from_binding(b, Some(c)))
            }
            _ => return Ok(false),
        }
    }
    if findings.is_empty() {
        return Ok(false);
    }
    let worker = crate::coordinator::resume_check::binding::candidate(root, task)?;
    if crate::git::is_dirty(&worker)? {
        return Ok(false);
    }
    crate::session_store::checkpoints::recovery::ensure_task_ready(root, &task.id)?;
    let mut next = task.clone();
    next.task_runtime.resume_checks.clear();
    next.set_workflow_state(WorkflowState::Reviewing);
    next.task_runtime
        .extra
        .insert("compliance_review_required".into(), json!(true));
    engine::apply_review_phase_success_typed(
        &mut next,
        engine::ReviewVerdict::ChangesRequested,
        &crate::coordinator::helpers::now_iso_coordinator(),
    )?;
    next.task_runtime.extra.insert(
        "review_objections".into(),
        json!({"attempt":block.attempt_id,"findings":findings,"protocol_repair":repair}),
    );
    *task = next;
    Ok(true)
}
