//! Reviewed recovery of checkpoint/dispatch context drift. No provider-specific behavior.
mod active;
pub(crate) mod development;
pub(crate) mod handoff;
mod infrastructure;
mod inspection;
mod replacement;
pub use infrastructure::{authority_timeout, merge_checkpoint_failure};
pub(crate) use inspection::{retry_inputs, retry_ownership};
pub(crate) use replacement::Replacement;
mod assignment;
pub(crate) use assignment::{check_worker, retry_worker};
pub use assignment::{guard_fresh_retry, prelaunch_block, queued_prelaunch, recover_prelaunch};
mod context;
mod maintenance;
mod publication;
pub(super) use maintenance::registry;
mod restart;
mod retained;
mod reviewed_contract;
mod workless;
pub use maintenance::maintain;
pub use restart::restart_revision;
pub(super) use reviewed_contract::fresh_review;
#[cfg(test)]
pub(crate) mod tests;
use super::*;
use crate::coordinator::tick_progress::recovery::{report, Step};
use rusqlite::TransactionBehavior;

/// Stable diagnostic identifier under the existing E903 precondition contract.
pub const CODE: &str = "MACC-CHECKPOINT-CONTEXT-DRIFT";
pub const SIZE_LIMIT: &str = "MACC-CHECKPOINT-SIZE";
/// Exact retained bytes/index changed after their checkpoint. This is not
/// evidence of a missing device, a human decision or a transferred worktree.
pub const WORKTREE_DRIFT: &str = "MACC-CHECKPOINT-WORKTREE-DRIFT";

/// Preserve a native prerequisite when it is encountered during checkpoint inspection.
pub fn diagnostic_code(message: &str) -> &'static str {
    ["DM_PENDING", SIZE_LIMIT, WORKTREE_DRIFT]
        .into_iter()
        .find(|code| {
            message
                .split_whitespace()
                .any(|word| word.strip_suffix(':') == Some(*code))
        })
        .unwrap_or(CODE)
}

/// Keep session claims excluded throughout a physical worktree ownership repair.
pub(crate) fn idle_worktrees(
    root: &Path,
    worktrees: &[&Path],
) -> Result<Option<crate::session_store::AuthorityGuard>> {
    if !root.join(".macc/memory.db").exists()
        || !authority(root)?.is_some_and(|a| a.mode == "sqlite")
    {
        return Ok(None);
    }
    let guard = lock(root)?;
    let (db, _) = db::active(root)?;
    for worktree in worktrees {
        reservation::check_worker(root, worktree)?;
        super::lifecycle::idle(&db, &worktree.to_string_lossy())?;
    }
    Ok(Some(guard))
}

/// Preview and apply resolve the same actual worker and authoritative PRD as dispatch.
pub fn reconcile(root: &Path, id: &str, expected: Option<&str>) -> Result<Value> {
    reconcile_mode(root, id, expected, ReconcileMode::Operator)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReconcileMode<'a> {
    Integrated(&'a str),
    Development(&'a str, &'a str),
    Operator,
    Automatic,
    AuthorizedContract,
}

fn reconcile_mode(
    root: &Path,
    id: &str,
    expected: Option<&str>,
    mode: ReconcileMode<'_>,
) -> Result<Value> {
    let development = matches!(mode, ReconcileMode::Development(..));
    let inspection::Inspection {
        previous,
        context,
        reviewed,
        pending,
    } = inspection::scan(root, id, expected.is_some() || development, mode)?;
    let context::Context {
        mut current,
        detached_worker,
        payload,
        binding,
        materialization_required,
        published_task,
    } = context;
    let publication = payload
        .as_ref()
        .map(|payload| {
            publication::prepare(
                root,
                &previous,
                &current,
                payload,
                &binding,
                reviewed.as_ref(),
                expected.is_none() && !development,
            )
        })
        .transpose()?;
    let interrupted = publication.as_ref().is_some_and(|(_, pending)| *pending);
    if let ReconcileMode::Development(sha, claim) = mode {
        if interrupted || materialization_required {
            return Err(error(
                "Development publication requires an intact scoped PRD",
            ));
        }
        development::verify(&previous, &current, sha, claim, &binding)?;
        current.validation["commit_claim"] = json!(claim);
    }
    let automatic = matches!(
        mode,
        ReconcileMode::Automatic | ReconcileMode::Integrated(_) | ReconcileMode::Development(..)
    );
    // Recheck the exact receipt against the fresh scan with the task and
    // checkout reserved. Ancestor status alone cannot authorize a new HEAD.
    let mut handoff_sha = None;
    if let ReconcileMode::Integrated(expected_receipt) = mode {
        let proof = handoff::verify(root, id, &json!(previous), &json!(current), false)?;
        let handoff::Progress::Integrated(proof) = proof else {
            return Err(error(format!(
                "{CODE}: Git handoff no longer matches the checkout"
            )));
        };
        if proof.sha256 != expected_receipt {
            return Err(error(format!(
                "{CODE}: Git handoff changed during checkpoint recovery"
            )));
        }
        current.validation["git_handoff"] = json!(proof);
        handoff_sha = Some(expected_receipt);
    }
    if let Some(receipt) = &reviewed {
        current.validation["contract_receipt_sha256"] =
            json!(digest(receipt.to_string().as_bytes()));
    }
    let native_decision = reviewed
        .as_ref()
        .is_some_and(|r| r["authority"] == "native_decision");
    current.id = uuid::Uuid::new_v4().to_string();
    current.reason = match mode {
        ReconcileMode::Integrated(_) => handoff::VERIFIED,
        ReconcileMode::Development(..) => development::PUBLISHED,
        ReconcileMode::Automatic => "automatic_context_reconciliation",
        ReconcileMode::Operator => "operator_reconciliation",
        ReconcileMode::AuthorizedContract if native_decision => {
            "native_decision_contract_reconciliation"
        }
        ReconcileMode::AuthorizedContract => "reviewed_supervisor_contract_reconciliation",
    }
    .into();
    current.blocking_issues.push(match mode {
        ReconcileMode::Automatic | ReconcileMode::Integrated(_) | ReconcileMode::Development(..) => "Execution context aligned without changing requirements; all criteria and existing objections require revalidation",
        ReconcileMode::Operator => "Operator accepted current sources; all criteria and existing objections require revalidation",
        ReconcileMode::AuthorizedContract => "Exact authorized plan revision reconciled; retained work is not accepted and still requires qualification under the revised contract",
    }.into());
    current.blocking_issues.sort();
    current.blocking_issues.dedup();
    current.acceptance_criteria_ids = current.mandatory_task["tasks"][0]["acceptance_criteria"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .enumerate()
                .map(|(i, c)| {
                    c["id"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("AC-{:02}", i + 1))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut value = serde_json::to_value(&current).map_err(|e| error(e.to_string()))?;
    redact_evidence(&mut value);
    current = serde_json::from_value(value).map_err(|e| error(e.to_string()))?;
    let policy = policy::load(root)?;
    schema::check_mandatory_size(&current, policy.checkpoints.max_content_bytes)?;
    current.validation["max_content_bytes"] = json!(policy.checkpoints.max_finish_content_bytes);
    current.validation["max_finish_content_bytes"] =
        json!(policy.checkpoints.max_finish_content_bytes);
    current.validation["content_budget_setting"] = json!("max_finish_content_bytes");
    let inventory = inventory::Inventory::project(
        &mut current,
        policy.checkpoints.max_finish_content_bytes,
        "max_finish_content_bytes",
    )?;
    let sha = digest(
        json!([id, fingerprint(&current), binding])
            .to_string()
            .as_bytes(),
    );
    let (guard, mut db) = pending.publication(root, id, reviewed.as_ref())?;
    let validation_state: String = sql(db.query_row(
        "SELECT validation_state FROM task_checkpoints WHERE id=?1",
        [id],
        |r| r.get(0),
    ))?;
    if development && validation_state != "verified" {
        return Err(error(format!(
            "{CODE}: cannot promote an unverified development checkpoint"
        )));
    }
    let needs_context_update = validation_state == "needs_reconciliation"
        || fingerprint(&previous) != fingerprint(&current)
        || materialization_required
        || interrupted;
    let requires_review = previous.source_hashes != current.source_hashes;
    if automatic && requires_review {
        return Err(error(format!(
            "{CODE}: automatic recovery cannot accept changed task requirements"
        )));
    }
    let diagnostic = json!({"detached_worker":detached_worker,"code":CODE,"task_id":previous.task_id,"checkpoint_id":id,"previous_worktree":previous.worktree,"execution_worktree":current.worktree,"previous_source_hashes":previous.source_hashes,"current_source_hashes":current.source_hashes,"requires_contract_review":requires_review,"needs_context_update":needs_context_update,"materialization_required":materialization_required,"scoped_publication_pending":interrupted,"changed_fields":super::dispatch::changed_fields(&previous,&current),"changed_task_fields":changed_fields(&previous.mandatory_task,&current.mandatory_task),
        "published_contract":published_task.as_ref().map(|published| json!({"worker_assigned":false,"differs_from_worker_prd":published["tasks"][0]!=current.mandatory_task["tasks"][0],"changed_task_fields":changed_fields(&current.mandatory_task,published),"notice":"The task has no worker assignment, so the worker's worktree.prd.json was compared; it is not updated from the published contract"}))});
    if expected.is_none() && !development {
        drop(guard);
        return Ok(
            json!({"previous":previous,"current":current,"current_sha256":sha,"applied":false,"validation_state":validation_state,"diagnostic":diagnostic}),
        );
    }
    if !development && expected != Some(sha.as_str()) {
        return Err(error("Reconciliation source changed; preview again"));
    }
    let limits = policy::load(root)?.checkpoints;
    if policy.checkpoints.max_content_bytes != limits.max_content_bytes
        || policy.checkpoints.max_finish_content_bytes != limits.max_finish_content_bytes
    {
        return Err(error(
            "Checkpoint content limits changed during capture; preview again",
        ));
    }
    let tx = sql(db.transaction_with_behavior(TransactionBehavior::Immediate))?;
    super::lifecycle::idle(&tx, &previous.worktree)?;
    super::lifecycle::idle(&tx, &current.worktree)?;
    if let Some((publication, _)) = publication {
        publication.publish()?;
    }
    schema::insert(
        &tx,
        &current,
        policy.checkpoints.max_finish_content_bytes,
        inventory.as_ref(),
    )?;
    sql(tx.execute(
        "UPDATE task_checkpoints SET validation_state='reconciled' WHERE id=?1",
        [id],
    ))?;
    sql(tx.execute("UPDATE logical_sessions SET status='rotated' WHERE project_id=?1 AND task_id=?2 AND role=?3 AND status='available'",params![current.project_id,current.task_id,current.role]))?;
    db::event(
        &tx,
        id,
        "checkpoint_reconciled",
        json!({"code":CODE,"replacement_checkpoint":current.id,"git_handoff_sha256":handoff_sha,"reviewed_sha256":sha,"automatic":mode != ReconcileMode::Operator,"diagnostic":diagnostic,"contract_transition":reviewed,
            "supervised_contract":reviewed.as_ref().filter(|_| !native_decision)}),
    )?;
    sql(tx.commit())?;
    drop(pending);
    drop(guard);
    report(
        root,
        &current.task_id,
        if handoff_sha.is_some() {
            Step::CheckpointPublished
        } else {
            Step::ContractPublished
        },
    );
    tracing::info!(code=CODE,task_id=%current.task_id,checkpoint=%current.id,worktree=%current.worktree,"Checkpoint execution context reconciled");
    Ok(json!({"current_sha256":sha,"checkpoint":current.id,"applied":true,"diagnostic":diagnostic}))
}

pub(super) fn changed_fields(previous: &Value, current: &Value) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    for task in [&previous["tasks"][0], &current["tasks"][0]] {
        if let Some(task) = task.as_object() {
            names.extend(task.keys().cloned());
        }
    }
    names
        .into_iter()
        .filter(|k| previous["tasks"][0][k] != current["tasks"][0][k])
        .collect()
}

/// Resolve only the current task's checkpoints. Automatic recovery never accepts changed contracts.
pub fn ensure_task_ready(root: &Path, task_id: &str) -> Result<()> {
    if !root.join(".macc/memory.db").exists()
        || !authority(root)?.is_some_and(|a| a.mode == "sqlite")
    {
        return Ok(());
    }
    maintain(root)?;
    if workless::retire(root, task_id, true)? {
        return Ok(()); // Nothing retained: the task restarts on its current contract.
    }
    if maintenance::registry(root)?
        .find_task(task_id)
        .is_some_and(crate::coordinator::phase_diagnostics::context_refresh_blocked)
    {
        // Requeue/unblock must keep the exact-state guard too: a later edit
        // cannot be laundered through general checkpoint reconciliation.
        return ensure_decision_context_ready(root, task_id);
    }
    let ids = {
        let _guard = lock(root)?;
        let (db, a) = db::active(root)?;
        if !ready(&db)? {
            return Ok(());
        }
        active::ids(root, &db, &a.project_id, task_id, false)?
    };
    for id in ids {
        let preview = reconcile(root, &id, None)?;
        if preview["validation_state"] == "fresh_review_required" {
            let parse =
                |v: &Value| serde_json::from_value(v.clone()).map_err(|e| error(e.to_string()));
            if preview["diagnostic"]["materialization_required"] == false
                && fresh_review(
                    root,
                    &parse(&preview["previous"])?,
                    &parse(&preview["current"])?,
                )?
            {
                continue; // prepare will rotate the reviewer, not rebind its old receipt.
            }
            return Err(error(format!("{CODE}: fresh review for task {task_id} cannot verify the published contract or checkout; inspect `macc session-store reconcile {id}`")));
        }
        // The wait flag is cleared when sync requeues the task, before the next
        // worker starts. Its publication receipt cannot authorize later edits.
        if preview["previous"]["reason"] == handoff::VERIFIED
            || (preview["diagnostic"]["needs_context_update"] == true
                && (matches!(
                    preview["previous"]["reason"].as_str(),
                    Some(
                        "native_decision_contract_reconciliation"
                            | "reviewed_supervisor_contract_reconciliation"
                    )
                ) || handoff::recorded(root, &id)?.is_some()))
        {
            return ensure_decision_context_ready(root, task_id);
        }
        if preview["diagnostic"]["requires_contract_review"] == true {
            if reviewed_contract::from_preview(root, &preview)?.is_some() {
                return ensure_decision_context_ready(root, task_id);
            }
            return Err(error(format!("{CODE}: task {task_id} checkpoint {id} differs from the dispatch contract. Review `macc session-store reconcile {id}` then apply with --expected-sha256 {}; unblock was not applied",preview["current_sha256"].as_str().unwrap_or_default())));
        }
        let before = &preview["previous"]["decision_context"]["contract_digest"];
        let after = &preview["current"]["decision_context"]["contract_digest"];
        if before.is_string() && after.is_string() && before != after {
            return ensure_decision_context_ready(root, task_id);
        }
        if preview["diagnostic"]["needs_context_update"] == true {
            reconcile_mode(
                root,
                &id,
                preview["current_sha256"].as_str(),
                ReconcileMode::Automatic,
            )?;
        }
    }
    Ok(())
}

/// A supervisor must establish checkpoint ownership before automatic recovery.
pub fn has_task_checkpoint(root: &Path, task: &str) -> Result<bool> {
    if !root.join(".macc/memory.db").exists()
        || !authority(root)?.is_some_and(|a| a.mode == "sqlite")
    {
        return Ok(false);
    }
    let (db, a) = db::ownership_snapshot(root)?;
    if !ready(&db)? {
        return Ok(false);
    }
    Ok(!task_checkpoint_ids(&db, &a.project_id, task)?.is_empty())
}

/// Stable evidence revision for supervisor wakeups; no Git scan or provider call.
pub fn revision(root: &Path, task_ids: &[String]) -> Result<Value> {
    if !root.join(".macc/memory.db").exists()
        || !authority(root)?.is_some_and(|a| a.mode == "sqlite")
    {
        return Ok(Value::Null);
    }
    let (db, a) = db::ownership_snapshot(root)?;
    if !ready(&db)? {
        return Ok(Value::Null);
    }
    let mut rows = Vec::new();
    for task in task_ids {
        let mut q = sql(db.prepare("SELECT id,role,content_sha256,validation_state FROM task_checkpoints c WHERE project_id=?1 AND task_id=?2 AND rowid=(SELECT rowid FROM task_checkpoints n WHERE n.project_id=c.project_id AND n.task_id=c.task_id AND n.role=c.role ORDER BY created_at DESC,rowid DESC LIMIT 1) ORDER BY role"))?;
        let records = sql(q.query_map(params![a.project_id, task], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        }))?;
        for record in records {
            let (id, role, sha, state) = sql(record)?;
            rows.push(
                json!({"task_id":task,"id":id,"role":role,"sha256":sha,"validation_state":state}),
            );
        }
        let mut leases = sql(db.prepare("SELECT l.owner_process_id,l.expires_at,l.heartbeat_at FROM session_leases l JOIN logical_sessions s ON s.id=l.logical_session_id WHERE s.project_id=?1 AND s.task_id=?2 ORDER BY l.logical_session_id"))?;
        for record in sql(leases.query_map(params![a.project_id, task], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        }))? {
            let (pid, expires, heartbeat) = sql(record)?;
            let alive = crate::coordinator::helpers::is_pid_running(pid);
            rows.push(json!({"task_id":task,"lease_owner_pid":pid,"expires_at":expires,"heartbeat_at":heartbeat,"owner_alive":alive,"recovery_ready":!alive && expires<=now()}));
        }
    }
    Ok(json!(rows))
}

/// Structured, non-mutating drift evidence for sync and supervisor clients.
pub fn diagnostics(root: &Path) -> Result<Vec<Value>> {
    if !root.join(".macc/memory.db").exists()
        || !authority(root)?.is_some_and(|a| a.mode == "sqlite")
    {
        return Ok(vec![]);
    }
    let registry = maintenance::registry(root)?;
    let ids = {
        let _guard = lock(root)?;
        let (db, _) = db::active(root)?;
        if !ready(&db)? {
            return Ok(vec![]);
        }
        let mut seen = std::collections::BTreeSet::new();
        super::list(&db)?
            .into_iter()
            .filter(|c| {
                c.validation_state != "retired"
                    && !registry
                        .find_task(&c.task_id)
                        .is_some_and(maintenance::delivered)
            })
            .filter(|c| seen.insert((c.task_id.clone(), c.role.clone())))
            .collect::<Vec<_>>()
    };
    let mut diagnostics = Vec::new();
    for checkpoint in ids {
        let id = checkpoint.id;
        match reconcile(root,&id,None) {
            Ok(v) if checkpoint.validation_state=="needs_reconciliation" || v["diagnostic"]["needs_context_update"]==true || v["diagnostic"]["requires_contract_review"]==true || v["diagnostic"]["previous_worktree"]!=v["diagnostic"]["execution_worktree"] => diagnostics.push(json!({"code":CODE,"task_id":checkpoint.task_id,"checkpoint_id":id,"diagnostic":v["diagnostic"],"next_command":format!("macc session-store reconcile {id} --expected-sha256 {}",v["current_sha256"].as_str().unwrap_or_default())})),
            Err(e) => {
                let message = e.to_string();
                let code = diagnostic_code(&message);
                diagnostics.push(json!({"code":code,"task_id":checkpoint.task_id,"checkpoint_id":id,"error":message}));
            }
            _ => {},
        }
    }
    Ok(diagnostics)
}

/// Transfer verified working-copy and index changes, retaining the source checkout.
/// The supervisor calls this with the coordinator stopped, before reconciliation.
pub fn preserve_task_work(root: &Path, task: &str) -> Result<Value> {
    let _roles = crate::coordinator::worktree_roles::lock(root)?;
    let _guard = lock(root)?;
    let (db, a) = db::active(root)?;
    let ownership = crate::process_ownership::OwnershipStore::load(root)?;
    if ownership.records.iter().any(|r| {
        r.process.kind == crate::process_ownership::ProcessKind::Coordinator
            && r.process
                .pid
                .is_some_and(|pid| crate::coordinator::helpers::is_pid_running(pid as i64))
    }) {
        return Err(error(
            "Stop the coordinator before transferring checkpoint work",
        ));
    }
    let registry = maintenance::registry(root)?;
    let mut transfers = std::collections::BTreeMap::new();
    for id in task_checkpoint_ids(&db, &a.project_id, task)? {
        let previous = load(&db, &id)?;
        super::lifecycle::idle(&db, &previous.worktree)?;
        reservation::check(root, task, Path::new(&previous.worktree))?;
        let inputs = context::inputs(root, &previous)?;
        reservation::check_worker(root, &inputs.target)?;
        let current = context::resolve(root, &previous, inputs, true)?.current;
        super::lifecycle::idle(&db, &current.worktree)?;
        if previous.source_hashes != current.source_hashes {
            return Err(error(format!(
                "{CODE}: retained work transfer cannot accept changed task requirements"
            )));
        }
        if previous.worktree != current.worktree {
            for c in [&previous, &current] {
                assignment::check_worker(root, &registry, task, Path::new(&c.worktree), &c.branch)?;
            }
            let (_, retained_sources) =
                git_state::task_sources(Path::new(&previous.worktree), &previous.task_id)?;
            if retained_sources != previous.source_hashes {
                return Err(error(format!("{CODE}: retained worker task contract changed or was reassigned; no files copied")));
            }
            for transfer in
                retained::prepare(Path::new(&previous.worktree), Path::new(&current.worktree))?
            {
                let destination = transfer.destination();
                if let Some(other) = transfers.insert(destination.clone(), transfer) {
                    if !other.compatible(&transfers[&destination]) {
                        return Err(error(format!(
                            "{CODE}: retained checkpoints disagree about {}; no transfer started",
                            destination.display()
                        )));
                    }
                }
            }
        }
    }
    let mut copied = Vec::new();
    for transfer in transfers.into_values() {
        let Some(receipt) = transfer.copy()? else {
            continue;
        };
        db::event(
            &db,
            task,
            "checkpoint_retained_file_copied",
            receipt.clone(),
        )?;
        copied.push(receipt);
    }
    Ok(json!({"task_id":task,"copied":copied,"source_preserved":true,"acceptance_inferred":false}))
}

fn task_checkpoint_ids(
    db: &rusqlite::Connection,
    project: &str,
    task: &str,
) -> Result<Vec<String>> {
    let mut q = sql(db.prepare("SELECT id FROM task_checkpoints c WHERE project_id=?1 AND task_id=?2 AND role!='merge_fix' AND validation_state!='retired' AND rowid=(SELECT rowid FROM task_checkpoints n WHERE n.project_id=c.project_id AND n.task_id=c.task_id AND n.role=c.role ORDER BY created_at DESC,rowid DESC LIMIT 1)"))?;
    let rows = sql(q.query_map(params![project, task], |r| r.get::<_, String>(0)))?;
    rows.map(sql).collect()
}

/// Refresh decision bindings only when the task and exact retained Git state match.
/// Current unresolved decisions remain prerequisites, regardless of consultation mode.
pub fn ensure_decision_context_ready(root: &Path, task: &str) -> Result<()> {
    decision_context_ready(root, task, true).map(|_| ())
}

/// Validate the same exact-state guards without reconciling checkpoints.
pub fn preview_decision_context(root: &Path, task: &str) -> Result<()> {
    decision_context_ready(root, task, false).map(|_| ())
}

/// Called by the registry owner while projecting the resolved decision. Restore
/// only an assignment independently verified by checkpoint reconciliation.
pub(crate) fn resume_task_context(
    root: &Path,
    task: &mut crate::coordinator::model::Task,
) -> Result<()> {
    if let Some((path, branch)) = decision_context_ready(root, &task.id, true)? {
        if task.worktree_path().is_none()
            && crate::coordinator::phase_diagnostics::context_refresh_blocked(task)
        {
            let worker = task.ensure_worktree();
            worker.worktree_path = Some(path);
            worker.branch = Some(branch);
        }
    }
    Ok(())
}

fn decision_context_ready(
    root: &Path,
    task: &str,
    apply: bool,
) -> Result<Option<(String, String)>> {
    if crate::coordinator::decisions::pending_for_task(root, task)?.is_some() {
        return Err(error(
            "A native decision is still unresolved; context refresh cannot answer it",
        ));
    }
    if !root.join(".macc/memory.db").exists()
        || !authority(root)?.is_some_and(|a| a.mode == "sqlite")
    {
        return Ok(None);
    }
    if workless::retire(root, task, apply)? {
        return Ok(None); // Nothing retained: no execution context to refresh.
    }
    let ids = {
        let _guard = lock(root)?;
        let (db, a) = db::active(root)?;
        if !ready(&db)? {
            return Ok(None);
        }
        let ids = active::ids(root, &db, &a.project_id, task, true)?;
        // Avoid rescanning retained evidence on every waiting tick. The actual
        // capture still reserves all inputs atomically under authority later.
        if apply {
            for id in &ids {
                let checkpoint = load(&db, id)?;
                reservation::check(root, task, Path::new(&checkpoint.worktree))?;
            }
        }
        ids
    };
    let check_writer = || -> Result<()> {
        if let Some(cause) = maintenance::registry(root)?
            .find_task(task)
            .and_then(crate::coordinator::repair_handoff::checkout::busy)
        {
            return Err(cause);
        }
        Ok(())
    };
    let check_preview = !apply && !ids.is_empty();
    if check_preview {
        check_writer()?;
    }
    let mut plans = Vec::new();
    let mut historical_reviews = Vec::new();
    let mut assignment = None;
    for id in ids {
        let preview = reconcile(root, &id, None)?;
        let before = &preview["previous"];
        let after = &preview["current"];
        let handoff = match handoff::verify(root, &id, before, after, apply)? {
            handoff::Progress::Integrated(proof) => Some(proof.sha256),
            handoff::Progress::Unchanged => None,
            handoff::Progress::Pending if apply => return decision_context_ready(root, task, true),
            handoff::Progress::Pending => continue,
        };
        let reviewed = if before["source_hashes"] != after["source_hashes"]
            || before["decision_context"]["contract_digest"]
                != after["decision_context"]["contract_digest"]
        {
            reviewed_contract::from_preview(root, &preview)?.is_some()
        } else {
            false
        };
        for field in ["worktree", "branch", "source_revision", "source_hashes"] {
            if (field == "source_hashes" && reviewed)
                || (field == "source_revision" && handoff.is_some())
            {
                continue;
            }
            if preview["previous"][field] != preview["current"][field] {
                return Err(error(format!(
                    "{}: task {task} checkpoint {id} phase={} role={}: decision-only refresh refused: {field} changed; previous={} current={}; original work preserved",
                    CODE,preview["previous"]["phase"],preview["previous"]["role"],preview["previous"][field],preview["current"][field]
                )));
            }
        }
        for field in ["plan_id", "contract_digest"] {
            if field == "contract_digest" && reviewed {
                continue;
            }
            if preview["previous"]["decision_context"][field]
                != preview["current"]["decision_context"][field]
            {
                let published = &preview["diagnostic"]["published_contract"];
                let detail = if published["differs_from_worker_prd"] == true {
                    format!("; the task has no worker assignment and its worker's worktree.prd.json predates the published contract (changed fields: {}); retained work must be reattached or the task restarted on the published contract", published["changed_task_fields"])
                } else {
                    String::new()
                };
                return Err(error(format!(
                    "{}: task {task} checkpoint {id} phase={} role={}: decision-only refresh refused: {field} changed{detail}",
                    CODE,preview["previous"]["phase"],preview["previous"]["role"]
                )));
            }
        }
        if preview["diagnostic"]["requires_contract_review"] == true && !reviewed {
            return Err(error(
                "Decision refresh requires reviewed task reconciliation",
            ));
        }
        if !reviewed
            && preview["diagnostic"]["materialization_required"] == true
            && before["source_hashes"] == after["source_hashes"]
        {
            return Err(error(format!(
                "{CODE}: task {task} checkpoint {id}: the worker's worktree.prd.json no longer matches the unchanged published contract; inspect local changes before reconciliation"
            )));
        }
        if handoff.is_none()
            && (before["worktree_dirty_digest"] != after["worktree_dirty_digest"]
                || before["worktree_content_digest"] != after["worktree_content_digest"])
        {
            let files = after["changed_files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>();
            let count = after["validation"]["changed_file_inventory"]["count"]
                .as_u64()
                .unwrap_or(files.len() as u64);
            let sample = files
                .iter()
                .take(12)
                .copied()
                .collect::<Vec<_>>()
                .join(", ");
            let worker = after["worktree"].as_str().unwrap_or("unknown");
            let phase = before["phase"].as_str().unwrap_or("unknown");
            let role = before["role"].as_str().unwrap_or("unknown");
            let sha = preview["current_sha256"]
                .as_str()
                .ok_or_else(|| error("Checkpoint preview has no confirmation digest"))?;
            let capture_notice = if before["reason"] == "invocation_started" {
                "No final checkpoint was captured for this invocation; its starting snapshot cannot establish the provenance of the retained changes."
            } else {
                "The retained work differs from the last saved checkpoint."
            };
            return Err(crate::MaccError::CheckpointWorktreeReview {
                id: id.clone(),
                sha: sha.into(),
                message: format!(
                    "{task} · {phase} phase\n{capture_notice}\nWorker: {worker}\nCurrent changed paths ({count}): {sample}\nContract revision authorized: {reviewed}. Keeping these changes refreshes the checkpoint, not acceptance. Review the diff before confirming; qualification remains open.\n{CODE} · {WORKTREE_DRIFT} · phase={phase} role={role} · inspect retained or external writes (worktree_dirty_digest or content)."
                ),
            });
        }
        if preview["diagnostic"]["detached_worker"] == true {
            let path = after["worktree"]
                .as_str()
                .ok_or_else(|| error("Missing checkpoint worktree"))?;
            let branch = after["branch"]
                .as_str()
                .ok_or_else(|| error("Missing checkpoint branch"))?;
            let candidate = (path.to_owned(), branch.to_owned());
            if assignment
                .as_ref()
                .is_some_and(|previous| previous != &candidate)
            {
                return Err(error("Multiple retained workers match this task. Inspect the checkpoints before resuming."));
            }
            assignment = Some(candidate);
        }
        if apply {
            report(
                root,
                task,
                if handoff.is_some() {
                    Step::IntegratedSnapshot
                } else {
                    Step::RetainedSnapshot
                },
            );
        }
        plans.push((id, preview, reviewed, handoff));
    }
    if !apply {
        if check_preview {
            check_writer()?;
        }
        return Ok(None);
    }
    // Keep historical review payloads intact. A new review must recapture the
    // corrected code and get a new provider context; its old receipt grants nothing.
    for (_, preview, _, _) in &plans {
        if preview["previous"]["role"] == "performer" && preview["previous"]["phase"] == "fix" {
            let _guard = lock(root)?;
            let (db, a) = db::active(root)?;
            if let Some(review) = latest(&db, &a.project_id, task, "reviewer")? {
                historical_reviews.push(review.id);
            }
        }
    }
    if !historical_reviews.is_empty() {
        let _guard = lock(root)?;
        let (mut db, _) = db::active(root)?;
        let tx = sql(db.transaction_with_behavior(TransactionBehavior::Immediate))?;
        for id in historical_reviews {
            if sql(tx.execute("UPDATE task_checkpoints SET validation_state='fresh_review_required' WHERE id=?1 AND validation_state NOT IN ('retired','fresh_review_required')",[&id]))? > 0 {
                db::event(&tx,&id,"fresh_review_required",json!({"task_id":task,"reason":"Retained correction context refreshed; historical review cannot approve current work"}))?;
            }
        }
        sql(tx.commit())?;
    }
    for (id, preview, reviewed, handoff) in plans {
        if preview["diagnostic"]["needs_context_update"] == true {
            reconcile_mode(
                root,
                &id,
                preview["current_sha256"].as_str(),
                if let Some(sha) = handoff.as_deref() {
                    ReconcileMode::Integrated(sha)
                } else if reviewed {
                    ReconcileMode::AuthorizedContract
                } else {
                    ReconcileMode::Automatic
                },
            )?;
        }
    }
    Ok(assignment)
}
