use super::refresh::{Budget, Stage};
use super::*;
use crate::coordinator::tick_progress::recovery::{report, Step};
use crate::session_store::checkpoints::recovery;
use crate::{
    coordinator::{model::TaskRegistry, RuntimeStatus, WorkflowState},
    Result,
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

pub fn controller_lock(root: &Path) -> Result<Option<crate::fs_lock::AdvisoryLock>> {
    if crate::git::git_common_dir(root).is_ok() {
        crate::persistent::prepare(root)?;
    }
    if !policy(root)?.enabled {
        return Ok(None);
    }
    let path = Store::location(root)?.with_file_name("controller.lock");
    Ok(Some(crate::fs_lock::AdvisoryLock::acquire(
        &path,
        Duration::ZERO,
        "durable decision controller",
    )?))
}
pub fn recover(root: &Path) -> Result<()> {
    if !policy(root)?.enabled {
        return Ok(());
    }
    let mut store = Store::open(root)?;
    store.recover_operations()?;
    store.project(root)?;
    Ok(())
}
pub fn publication_lock(root: &Path) -> Result<Option<crate::fs_lock::AdvisoryLock>> {
    if !policy(root)?.enabled {
        return Ok(None);
    }
    Ok(Some(Store::open(root)?.mutation_lock()?))
}
/// Synchronize decision state and its dependency explanations as one unit.
pub fn sync(root: &Path, prd: &Path, registry: &mut TaskRegistry) -> Result<()> {
    sync_with_blocks(root, prd, registry).map(|_| ())
}

/// The native registry writer also reports the affected task IDs.
pub(crate) fn sync_with_blocks(
    root: &Path,
    prd: &Path,
    registry: &mut TaskRegistry,
) -> Result<Vec<String>> {
    apply_decisions(root, prd, registry)?;
    Ok(crate::coordinator::task_selector::reconcile_task_blocks(
        registry,
        &crate::coordinator::helpers::now_iso_coordinator(),
    ))
}

fn apply_decisions(root: &Path, prd: &Path, registry: &mut TaskRegistry) -> Result<()> {
    let p = policy(root)?;
    if !p.enabled {
        for task in &mut registry.tasks {
            if task.manual_review_held() {
                continue;
            }
            if task
                .task_runtime
                .extra
                .remove("native_context_refresh")
                .is_some()
            {
                task.task_runtime.set_last_error_details("E903","decision_context_refresh","DM_STALE: decision control disabled; reconcile changed authority before resuming");
            }
        }
        return Ok(());
    }
    let cfg = crate::load_canonical_config(&crate::ProjectPaths::from_root(root).config_path)?;
    let reference =
        crate::config::CoordinatorConfigResolved::resolve(cfg.automation.coordinator.as_ref())
            .reference_branch;
    let mut store = Store::open(root)?;
    store.project(root)?;
    let mut plan = store.ensure_plan(root, prd, &reference, registry)?;
    store.import_legacy(root, &plan)?;
    store.import_planner_requests(&plan, &p)?;
    store.reconcile_waiting_decisions(&plan, &p)?;
    store.refresh_conditions(&plan, &p)?;
    store.expire_requests(&plan)?;
    store.reevaluate_pending(&plan, &p)?;
    store.recover_plan_publications(&plan, registry)?;
    plan = store.plan(&plan.id)?;
    store.project(root)?;
    let published_prd = PublishedPrd::for_plan(&store, &plan)?;
    let decisions = store.applicable_decisions(&plan)?;
    let resume_failures = store.resume_failures(&plan)?;
    let budget = Budget::new(root, &reference, &plan, &p);
    let reconciled_here: std::collections::BTreeSet<_> = decisions
        .iter()
        .map(|d| {
            store
                .project_instruction_reconciled_for_plan(d, &plan)
                .map(|ready| (d.id.clone(), ready))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|(id, ready)| ready.then_some(id))
        .collect();
    registry
        .extra
        .entry("decision_execution_id".into())
        .or_insert_with(|| json!(uuid::Uuid::new_v4().to_string()));
    let mut satisfied = crate::coordinator::task_selector::effective_dependency_ids(
        registry,
        registry.external_merged_task_ids.iter(),
    );
    for task in &mut registry.tasks {
        if task.manual_review_held() {
            continue;
        }
        if task.is_merged() {
            continue;
        }
        let active = task
            .task_runtime
            .pid
            .is_some_and(crate::coordinator::helpers::is_pid_running)
            || crate::coordinator::control_plane::phase_owner::busy(root, task)?;
        let source = super::graph::task(&plan.graph, &task.id)?;
        if source.get("decision_disposition").is_some() {
            task.task_runtime
                .extra
                .insert("decision_quarantine".into(), json!(true));
            if !active {
                task.set_workflow_state(WorkflowState::Abandoned);
                task.task_runtime.set_status(RuntimeStatus::Idle);
            }
            continue;
        }
        let pending = decisions.iter().find(|d| {
            blocks_task(&d.status)
                && !reconciled_here.contains(&d.id)
                && store.decision_applies(&plan, d, &task.id).unwrap_or(false)
        });
        if let Some(decision) = pending.filter(|d| {
            matches!(
                d.status.as_str(),
                "awaiting_effects" | "investigating_requested"
            ) && d.request.task_id == task.id
                && !d
                    .request
                    .topic
                    .as_deref()
                    .is_some_and(|s| s.starts_with("supervisor-response:"))
                && !task.is_human_approval_gate()
        }) {
            let allowed =
                store.planning_attempts(&decision.id)? < p.investigation.max_rounds as usize;
            if allowed || active {
                if !active {
                    // Re-arm the retained handoff whenever it is missing, not
                    // only on first sight of the decision: a performer that
                    // filed this decision itself was already marked as its
                    // planner while running, and the dispatch claim consumes
                    // the handoff. Without it the selector parks the retained
                    // worktree forever ("not resumable: runtime=idle"). The
                    // planning budget above bounds the extra rounds.
                    let first_sight = task
                        .task_runtime
                        .extra
                        .get("decision_planning")
                        .and_then(serde_json::Value::as_str)
                        != Some(decision.id.as_str());
                    let handoff_missing = !task
                        .task_runtime
                        .extra
                        .contains_key(crate::coordinator::repair_handoff::RESUME_KEY);
                    if (first_sight || handoff_missing) && task.has_worktree_attached() {
                        let Some(base) = crate::coordinator::retained_reconciliation::reconcile(
                            root,
                            task,
                            &reference,
                            published_prd.as_ref(),
                            false,
                        ) else {
                            continue;
                        };
                        task.task_runtime.extra.insert(crate::coordinator::repair_handoff::RESUME_KEY.into(),json!({"base":base,"evidence":"Prepare only the recorded answer's graph effects; retained source is read-only"}));
                    }
                    task.set_workflow_state(WorkflowState::Todo);
                    task.task_runtime.set_status(RuntimeStatus::Idle);
                    task.task_runtime.clear_last_error_details();
                    task.task_runtime.last_error = None;
                }
                task.task_runtime
                    .extra
                    .insert("decision_planning".into(), json!(decision.id));
                task.task_runtime
                    .extra
                    .insert("decision_wait".into(), json!(decision.id));
                continue;
            }
        }
        task.task_runtime.extra.remove("decision_planning");
        // A running consumer can acquire its own error after the decision
        // was projected. Resolution of the old wait must not retry this error.
        if task
            .task_runtime
            .extra
            .get("decision_wait_owner")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|owner| super::waiting::independent_consumer_failure(task, owner))
        {
            super::waiting::clear_wait_binding(&mut task.task_runtime);
        }
        if let Some(decision) = pending {
            if super::waiting::independent_consumer_failure(task, &decision.request.task_id) {
                continue;
            }
            task.task_runtime.extra.remove("native_context_refresh");
            let pending = super::waiting::PendingDecision::for_task(decision, &task.id);
            if active {
                pending.record_binding(&mut task.task_runtime);
            } else {
                task.set_workflow_state(WorkflowState::Blocked);
                pending.apply(&mut task.task_runtime);
            }
            continue;
        }
        // Dependency explanations can quote their root's native DM_STALE.
        // They neither own that invocation nor authorize requeuing this task.
        if !active {
            store.restore_applied_instruction_wait(&plan, task)?;
        }
        let refresh = task.task_runtime.last_error_code.as_deref() != Some("E905")
            && (task.task_runtime.extra.contains_key("decision_wait")
                || task
                    .task_runtime
                    .last_error_message
                    .as_deref()
                    .is_some_and(|s| s.contains("DM_STALE")));
        // An applied answer may have already cleared decision_wait before a
        // subsequent launch check detects drift. A stale observation alone
        // must never grant a retry or replace an unrelated failure.
        let preview = (refresh || task.state == "todo" || task.is_active())
            && resume_failures.iter().any(|item| item.task_id == task.id);
        if !active && !task.is_human_approval_gate() && (refresh || preview) {
            if budget.throttled(task) {
                continue;
            }
            if preview {
                if !budget.run(task, Stage::Decision, |task| {
                    store
                        .context(&plan, &task.id, "resume-preview", task.current_phase(), &p)
                        .map(|_| ())
                }) {
                    continue;
                }
                if !refresh
                    && !budget.run(task, Stage::Checkpoint, |task| {
                        recovery::preview_decision_context(root, &task.id)
                    })
                {
                    continue;
                }
            }
        }
        if refresh && !active && !task.is_human_approval_gate() {
            let published_target = crate::coordinator::phase_diagnostics::decision_wait_id(task)
                .and_then(|id| {
                    decisions
                        .iter()
                        .find(|d| d.id == id && d.request.task_id == task.id)
                })
                .and_then(PublishedPrd::for_decision);
            let publication = published_target.as_ref().or(published_prd.as_ref());
            if crate::coordinator::retained_reconciliation::cached_failure(
                root,
                task,
                &reference,
                publication,
            ) {
                continue;
            }
            if !budget.run(task, Stage::Checkpoint, |task| {
                if let Some(cause) = crate::coordinator::repair_handoff::checkout::busy(task) {
                    return Err(cause);
                }
                recovery::resume_task_context(root, task)
            }) {
                continue;
            }
            if task.has_worktree_attached() {
                let Some(base) = crate::coordinator::retained_reconciliation::reconcile(
                    root,
                    task,
                    &reference,
                    publication,
                    true,
                ) else {
                    if crate::coordinator::conflict_repair::repairing(task) {
                        refresh::clear(task);
                        // The resolved decision is consumed: the task now runs
                        // its conflict-resolution phase, then resumes.
                        super::waiting::clear_wait_binding(&mut task.task_runtime);
                    } else {
                        task.task_runtime
                            .extra
                            .entry("decision_wait".into())
                            .or_insert_with(|| json!("context_refresh"));
                    }
                    continue;
                };
                // The checkout, checkpoint and registry are three separate durable
                // writes. Confirm the final revision even on a replay with no Git delta.
                if !budget.run(task, Stage::Finalize, |task| {
                    recovery::handoff::finalize(root, task, &base)
                }) {
                    continue;
                }
                report(root, &task.id, Step::Finalized);
                task.task_runtime.extra.insert(crate::coordinator::repair_handoff::RESUME_KEY.into(),json!({"base":base,"evidence":"Durable decision resolved; resume with current context"}));
            }
            refresh::clear(task);
            let next_state = crate::coordinator::retained_reconciliation::resume_state(root, task);
            task.set_workflow_state(next_state);
            task.task_runtime.set_status(RuntimeStatus::Idle);
            task.task_runtime.pid = None;
            task.task_runtime.clear_last_error_details();
            task.task_runtime.last_error = None;
            super::waiting::clear_wait_binding(&mut task.task_runtime);
        }
        if p.human_question_min_risk != Consultation::NeverAsk {
            task.task_runtime.extra.remove("delegated_gate_resolution");
        }
        if task.is_human_approval_gate() && p.human_question_min_risk == Consultation::NeverAsk {
            // The gate outcome is delegated, not a human vote. Revalidate its
            // exact current subject every cycle before deriving satisfaction.
            if !task.dependencies.iter().all(|d| satisfied.contains(d)) {
                satisfied.remove(&task.id);
                continue;
            }
            if super::delegation::resolve(&mut store, &plan, task, &p, &reference, root)? {
                satisfied.insert(task.id.clone());
            } else {
                satisfied.remove(&task.id);
            }
        }
    }
    registry
        .extra
        .insert("decision_plan_id".into(), json!(plan.id));
    Ok(())
}

pub fn prepare_context(
    root: &Path,
    task_id: &str,
    phase: &str,
    worktree: &Path,
    attempt: &str,
) -> Result<Option<(ContextPackage, PathBuf)>> {
    let mut registry = registry(root)?;
    let repair = registry
        .find_task(task_id)
        .map(RepairBinding::from_task)
        .transpose()?
        .flatten();
    let p = policy(root)?;
    if !p.enabled && repair.is_none() {
        return Ok(None);
    }
    validate_context_identity(task_id, attempt, phase)?;
    let (mut store, plan) = if p.enabled {
        active_plan(root)?
    } else {
        // Only register the task's PRD to issue its handoff receipt. Do not
        // import, project or enable decision requests for this project.
        let config =
            crate::load_canonical_config(&crate::ProjectPaths::from_root(root).config_path)?;
        let coordinator = config.automation.coordinator.as_ref();
        let prd = crate::prd_queue::active_path(root, coordinator, None)?;
        let reference =
            crate::config::CoordinatorConfigResolved::resolve(coordinator).reference_branch;
        let mut store = Store::open(root)?;
        let plan = store.ensure_plan(root, &prd, &reference, &registry)?;
        (store, plan)
    };
    let context = store.context(&plan, task_id, attempt, phase, &p)?;
    if context.repair != repair {
        return Err(error(
            "DM_STALE: decision plan differs from the active worker repair binding",
        ));
    }
    let semantic_digest = digest(&json!([
        context.contract_digest,
        context.bindings,
        context.policy,
        context.plan_context,
        context.dependency_contracts,
        context.artifacts
    ]));
    let semantic_digest = repair
        .as_ref()
        .map(|r| digest(&json!([semantic_digest, r])))
        .unwrap_or(semantic_digest);
    if registry
        .find_task(task_id)
        .and_then(|t| t.task_runtime.extra.get("decision_bindings_digest"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|old| old != semantic_digest)
    {
        if crate::session_store::is_sqlite(root)? {
            let _session_lock = crate::session_store::lock(root)?;
            let (db, authority) = crate::session_store::active_database(root)?;
            store::sql(db.execute("UPDATE logical_sessions SET status='rotated' WHERE project_id=?1 AND task_id=?2 AND status='available'",rusqlite::params![authority.project_id,task_id]))?;
        }
        if let Some(task) = registry.find_task_mut(task_id) {
            task.task_runtime.active_session_id = None;
            task.task_runtime.last_session_id = None;
            task.task_runtime.last_session_tool = None;
        }
    }
    let issued = store.issue(&plan, task_id, attempt, phase, worktree, &p)?;
    if let Some(task) = registry.find_task_mut(task_id) {
        task.task_runtime
            .extra
            .insert("decision_bindings_digest".into(), json!(semantic_digest));
        task.task_runtime.extra.insert("decision_context".into(),json!({"plan_id":plan.id,"attempt_id":attempt,"phase":phase,"digest":issued.0.context_digest,"graph_version":issued.0.graph_version,"decision_epoch":issued.0.decision_epoch,"contract_digest":issued.0.contract_digest}));
        task.task_runtime.extra.insert(
            "decision_has_bindings".into(),
            json!(issued
                .0
                .bindings
                .iter()
                .any(|b| !b.resolution.as_ref().is_some_and(|r| r.advisory))),
        );
    }
    crate::coordinator::state::coordinator_state_registry_save(
        root,
        &BTreeMap::new(),
        &registry.to_value()?,
    )?;
    Ok(Some(issued))
}
pub(crate) fn blocks_task(status: &str) -> bool {
    matches!(
        status,
        "pending_human"
            | "rejected"
            | "conflict"
            | "investigating"
            | "expired"
            | "awaiting_effects"
            | "awaiting_supervisor"
            | "awaiting_publication"
            | "conditional"
            | "investigating_requested"
            | "blocked_external"
            | "waiting_dependency"
    )
}

pub fn merge_ready(root: &Path, task_id: &str) -> Result<()> {
    check_merge_receipt(root, task_id, false)
}

pub(crate) fn check_merge_receipt(
    root: &Path,
    task_id: &str,
    review_skipped_at_limit: bool,
) -> Result<()> {
    let p = policy(root)?;
    if !p.enabled {
        return Ok(());
    }
    let (store, plan) = active_plan(root)?;
    let registry = registry(root)?;
    let task = registry
        .find_task(task_id)
        .ok_or_else(|| error("Missing merge task"))?;
    let info = task
        .task_runtime
        .extra
        .get("decision_context")
        .ok_or_else(|| error("No decision context receipt for merge"))?;
    let attempt = info["attempt_id"].as_str().unwrap_or_default();
    let phase = info["phase"].as_str().unwrap_or_default();
    let context = store.read_context(&plan.id, attempt, phase)?;
    let fresh = store.context(&plan, task_id, attempt, phase, &p)?;
    if context.context_digest != fresh.context_digest {
        return Err(error(
            "DM_STALE: merge context no longer matches applicable decisions",
        ));
    }
    let receipt: Option<String> = store::sql(store.db.query_row(
        "SELECT receipt FROM contexts WHERE plan_id=?1 AND attempt_id=?2 AND phase=?3",
        rusqlite::params![plan.id, attempt, phase],
        |r| r.get(0),
    ))?;
    let receipt: ContextReceipt =
        store::decode(&receipt.ok_or_else(|| error("Context was not delivered"))?)?;
    if receipt.completion_status != "accepted" {
        return Err(error(
            "Context completion was not accepted; inspect freshness/compliance diagnostics",
        ));
    }
    if !receipt.acknowledged {
        return Err(error("Missing model context acknowledgement"));
    }
    if !review_skipped_at_limit
        && context
            .bindings
            .iter()
            .any(|b| !b.resolution.as_ref().is_some_and(|r| r.advisory))
        && phase != "review"
    {
        return Err(error(
            "Applicable decisions require independent review before merge",
        ));
    }
    if phase == "review" {
        let worktree = task
            .worktree_path()
            .ok_or_else(|| error("Missing reviewed worktree"))?;
        if receipt.reviewed_commit.as_deref()
            != Some(crate::git::head_commit(Path::new(worktree))?.as_str())
            || crate::git::is_dirty(Path::new(worktree))?
        {
            return Err(error("DM_STALE: reviewed artifacts changed; repeat independent review before publication"));
        }
    }
    if review_skipped_at_limit {
        for d in store.applicable_decisions(&plan)? {
            if blocks_task(&d.status)
                && !store.project_instruction_reconciled_for_plan(&d, &plan)?
                && store.decision_applies(&plan, &d, task_id)?
            {
                return Err(error(format!(
                    "DM_PENDING: Decision {} is {}",
                    d.id, d.status
                )));
            }
        }
    }
    for binding in &context.bindings {
        // A skipped review produces no reviewer evidence. Explicitly failed checks still block.
        if review_skipped_at_limit
            && phase != "review"
            && !receipt.compliance.contains_key(&binding.id)
        {
            continue;
        }
        if !binding.resolution.as_ref().is_some_and(|r| r.advisory)
            && !receipt
                .compliance
                .get(&binding.id)
                .is_some_and(|c| c.status == "pass")
        {
            return Err(error("Missing passing decision compliance evidence"));
        }
    }
    Ok(())
}

impl Store {
    pub fn resolve_delegated(&mut self, id: &str, policy: &Policy) -> Result<Decision> {
        if policy.human_question_min_risk != Consultation::NeverAsk {
            return Err(error("Full autonomy delegation is not active"));
        }
        self.resolve_by_policy(id, policy)
    }
    pub fn resolve_by_policy(&mut self, id: &str, policy: &Policy) -> Result<Decision> {
        let _fence = self.mutation_lock()?;
        self.resolve_by_policy_locked(id, policy)
    }
    pub(super) fn resolve_by_policy_locked(
        &mut self,
        id: &str,
        policy: &Policy,
    ) -> Result<Decision> {
        use super::store::*;
        use rusqlite::TransactionBehavior;
        let pending = self.decision(id)?;
        if pending.is_owner_question() {
            return Err(error("An explicit product owner answer is required"));
        }
        if pending.request.kind == "intervention" {
            return Err(error("An inaccessible external action cannot be delegated or fabricated; record a scoped capability diagnostic"));
        }
        if pending.requires_human_renewal {
            return Err(error("An earlier human rejection requires a new explicit human response; delegation cannot fabricate it"));
        }
        let latest = self.plan(&pending.plan_id)?;
        if pending.request.task_id != "*"
            && digest(&super::graph::contract(super::graph::task(
                &latest.graph,
                &pending.request.task_id,
            )?)) != pending.subject_digest
        {
            return Err(error(
                "Pending request subject changed; reconcile it before resolution",
            ));
        }
        let mut request = pending.request.clone();
        let mut triage = self.triage(&latest, &mut request, policy)?;
        if let Some(previous) = &pending.investigation {
            for (path, hash) in &previous.source_digests {
                triage
                    .report
                    .source_digests
                    .entry(path.clone())
                    .or_insert(hash.clone());
            }
            triage.report.rounds = triage.report.rounds.max(previous.rounds);
        }
        if !triage.report.missing_sources.is_empty() || !request.missing_facts.is_empty() {
            return Err(error(
                "Essential facts are still missing; bounded investigation cannot fabricate them",
            ));
        }
        if policy.human_question_min_risk != Consultation::NeverAsk
            && triage.reuse.is_none()
            && triage.standing.is_none()
            && (triage.mandatory || policy.human_question_min_risk.asks(triage.risk))
        {
            return Err(error("Current policy requires human intervention"));
        }
        let reuse = triage.reuse.as_ref();
        let apply_graph = reuse.is_none() && triage.standing.is_none();
        let proposed_graph = if apply_graph {
            if let Some(patch) = request.patch_for(request.recommended_option_id.as_deref()) {
                Some(self.preview_patch(&latest, patch, &registry(&self.root)?)?)
            } else {
                None
            }
        } else {
            None
        };
        let tx = sql(self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate))?;
        let mut d: Decision = decode(&sql(tx.query_row(
            "SELECT payload FROM requests WHERE id=?1",
            [id],
            |r| r.get::<_, String>(0),
        ))?)?;
        if !matches!(d.status.as_str(), "pending_human" | "investigating") {
            return Ok(d);
        }
        d.version += 1;
        d.request = request;
        d.status = if reuse.is_some_and(|d| {
            matches!(
                d.status.as_str(),
                "awaiting_effects" | "waiting_dependency" | "conditional"
            )
        }) {
            "waiting_dependency"
        } else if proposed_graph.is_none()
            && reuse.is_none()
            && triage.standing.is_none()
            && d.request
                .options
                .iter()
                .find(|o| Some(&o.id) == d.request.recommended_option_id.as_ref())
                .is_some_and(|o| o.requires_replan)
        {
            "awaiting_effects"
        } else {
            "resolved"
        }
        .into();
        d.domain = triage.domain;
        d.policy_reason = triage.reason;
        d.reused_from = reuse.map(|old| DecisionRef {
            id: old.id.clone(),
            version: old.version,
        });
        d.investigation = Some(triage.report);
        d.resolution = Some(Resolution {
            instruction_scope: InstructionScope::Task,
            response_mode: None,
            conditions: Vec::new(),
            artifacts: Vec::new(),
            answered_version: None,
            applied_patch: None,
            effects: String::new(),
            text: reuse
                .and_then(|d| d.resolution.as_ref())
                .map(|r| r.text.clone())
                .or_else(|| triage.standing.as_ref().map(|s| s.0.clone()))
                .unwrap_or_else(|| d.request.recommendation.clone()),
            selected_option_id: if let Some(old) = reuse {
                old.resolution
                    .as_ref()
                    .and_then(|r| r.selected_option_id.clone())
                    .filter(|id| d.request.options.iter().any(|o| o.id == *id))
            } else if let Some((_, choice)) = &triage.standing {
                choice
                    .clone()
                    .filter(|id| d.request.options.iter().any(|o| o.id == *id))
            } else {
                d.request.recommended_option_id.clone()
            },
            actor: "coordinator".into(),
            origin: if reuse.is_some() {
                "coordinator_reconciliation"
            } else if triage.standing.is_some() {
                "verified_existing_policy"
            } else {
                "delegated_autonomous"
            }
            .into(),
            policy_digest: digest(policy),
            recorded_at: now(),
            advisory: false,
            source_revision: d.request.subject_revision.clone(),
            attestation: None,
            fields: Default::default(),
            outcome: String::new(),
            patch_applied: apply_graph && proposed_graph.is_some(),
        });
        d.mark_publication_pending();
        sql(tx.execute(
            "UPDATE requests SET payload=?2 WHERE id=?1",
            rusqlite::params![id, encode(&d)?],
        ))?;
        let mut plan: Plan = decode(&sql(tx.query_row(
            "SELECT payload FROM plans WHERE id=?1",
            [&d.plan_id],
            |r| r.get::<_, String>(0),
        ))?)?;
        plan.decision_epoch += 1;
        if d.status == "resolved" {
            Self::supersede_in_transaction(&tx, &d, &mut plan)?;
        }
        if let (Some(patch), Some(graph)) = (
            d.request.patch_for(
                d.resolution
                    .as_ref()
                    .and_then(|r| r.selected_option_id.as_deref()),
            ),
            proposed_graph,
        ) {
            super::graph::commit_graph(
                &tx,
                &mut plan,
                patch,
                graph,
                "coordinator delegated_autonomous",
            )?;
        }
        save_plan(&tx, &plan)?;
        event(&tx, &plan.id, "decision.resolved", &d)?;
        sql(tx.commit())?;
        Ok(d)
    }
}

/// Trusted semantic binding; plan-wide watermarks remain diagnostic only.
pub fn checkpoint_binding(root: &Path, task: &str) -> Result<Option<serde_json::Value>> {
    let p = policy(root)?;
    if !p.enabled {
        return Ok(None);
    }
    let (store, plan) = active_plan(root)?;
    let c = store.context(&plan, task, "checkpoint", "dev", &p)?;
    // Component digests explain drift without persisting decision text or evidence.
    let mut plan_context = c.plan_context.clone().unwrap_or_default();
    let evidence = plan_context
        .as_object_mut()
        .and_then(|v| v.remove("operator_unblock_evidence"));
    Ok(Some(json!({
        "plan_id":plan.id,"contract_digest":c.contract_digest,"context_digest":c.context_digest,
        "graph_version":plan.graph_version,"decision_epoch":plan.decision_epoch,
        "fields":{
            "bindings":digest(&c.bindings), "policy":digest(&c.policy),
            "dependency_contracts":digest(&c.dependency_contracts),
            "plan_context":digest(&plan_context), "operator_unblock_evidence":digest(&evidence),
            "artifacts":digest(&c.artifacts), "repair":digest(&c.repair),
            "planning":digest(&c.planning), "plan_reconciliations":digest(&c.plan_reconciliations)
        }
    })))
}
pub fn compatible_checkpoint_binding(
    a: &Option<serde_json::Value>,
    b: &Option<serde_json::Value>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => ["plan_id", "contract_digest", "context_digest"]
            .iter()
            .all(|k| a[k] == b[k]),
        _ => false,
    }
}
