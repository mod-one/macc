use super::observations::Batch;
use super::{
    binding, error, observations, packets, verifier, Category, CheckRef, Outcome, Packet, Status,
};
use crate::config::{CoordinatorConfig, CoordinatorConfigResolved};
use crate::coordinator::EventKind;
use crate::coordinator::{
    decisions as dm, helpers,
    model::{ExternalBlockResolution, Task, TaskRegistry},
    repair_handoff, retained_reconciliation, state,
    types::CoordinatorEnvConfig,
    RuntimeStatus,
};
use crate::Result;
use serde_json::json;
use std::{
    path::Path,
    time::{Duration, Instant},
};

fn verify_binding(root: &Path, prd: &Path, task: &Task, packet: &Packet) -> Result<()> {
    if binding::version(root, prd, task, &packet.proposal)? != packet.binding {
        return Err(error(
            "The recorded block or candidate changed. A fresh diagnosis is required",
        ));
    }
    Ok(())
}

/// A new supervisor incident can reuse a still-current wait without another AI call.
pub fn waiting_checks<'a>(root: &Path, prd: &Path, task: &'a Task) -> Option<&'a [CheckRef]> {
    let checks = &task.task_runtime.resume_checks;
    if checks.is_empty()
        || checks.iter().any(|check| {
            check.category != Category::TechnicalCondition
                || check
                    .last
                    .as_ref()
                    .is_some_and(|outcome| outcome.status == Status::Error)
        })
    {
        return None;
    }
    let packets = checks
        .iter()
        .map(|check| {
            let packet = packets::load(root, check)?;
            verify_binding(root, prd, task, &packet)?;
            Ok(packet)
        })
        .collect::<Result<Vec<_>>>()
        .ok()?;
    binding::coverage(
        task,
        &packets.iter().map(|p| &p.proposal).collect::<Vec<_>>(),
    )
    .ok()?;
    Some(checks)
}

fn observe(
    batch: &mut Batch,
    root: &Path,
    task: &Task,
    packet: &Packet,
    digest: &mut Option<String>,
) -> Result<Outcome> {
    let p = &packet.proposal;
    let v = p
        .verifier
        .as_ref()
        .ok_or_else(|| error("Technical condition has no script"))?;
    let candidate = binding::candidate(root, task)?;
    let commit = &packet.binding["commit"];
    let deadline = Instant::now() + Duration::from_secs(3);
    let observation = match batch.collect(&v.source, &candidate, commit, deadline)? {
        observations::Reading::Observed(observation) => observation,
        observations::Reading::Missing(path) => {
            return Ok(Outcome {
                status: Status::Waiting,
                detail: format!(
                    "Supply {path} in the retained working directory for {}",
                    p.target
                ),
            })
        }
    };
    *digest = Some(dm::digest(&observation));
    verifier::evaluate(
        &v.script,
        &json!({"observation":observation,"target":p.target,"commit":commit,"now_unix":chrono::Utc::now().timestamp()}),
        deadline,
    )
}

fn observe_all(
    batch: &mut Batch,
    root: &Path,
    task: &Task,
    packets: &[Packet],
    refs: &mut [CheckRef],
) -> bool {
    let mut ready = true;
    for (packet, reference) in packets.iter().zip(refs) {
        if reference.category != Category::TechnicalCondition {
            // Observation cannot grant external access, a review or human approval.
            ready = false;
            continue;
        }
        reference.observation_sha256 = None;
        let outcome = observe(batch, root, task, packet, &mut reference.observation_sha256)
            .unwrap_or_else(|e| Outcome {
                status: Status::Error,
                detail: e.to_string(),
            });
        batch.finish(outcome.status == Status::Ready);
        ready &= outcome.status == Status::Ready;
        reference.last = Some(outcome);
        reference.checked_at = Some(helpers::now_iso_coordinator());
    }
    ready
}

fn check_task(
    batch: &mut Batch,
    root: &Path,
    prd: &Path,
    config: Option<&CoordinatorConfig>,
    task: &mut Task,
    refs: &mut [CheckRef],
    parked: bool,
) -> Result<bool> {
    let mut packets = refs
        .iter_mut()
        .map(|r| packets::load_for_replay(root, prd, task, r))
        .collect::<Result<Vec<_>>>()?;
    binding::coverage(
        task,
        &packets.iter().map(|p| &p.proposal).collect::<Vec<_>>(),
    )?;
    if !observe_all(batch, root, task, &packets, refs) {
        return Ok(false);
    }
    // A parked external PRD can request a turn. Only its active owner
    // may reconcile Git or clear the block, after a fresh observation.
    if parked && packets.iter().all(|p| p.proposal.decision.is_none()) {
        return Ok(false);
    }
    // Stage recovery in a copy. A failed reconciliation keeps the original task blocked.
    let mut next = task.clone();
    if packets.iter().all(|p| p.proposal.decision.is_none()) {
        crate::coordinator::worktree_recovery::recover_task(root, &mut next)?;
        crate::session_store::checkpoints::recovery::ensure_task_ready(root, &next.id)?;
        if next.has_worktree_attached() {
            let branch = CoordinatorConfigResolved::resolve(config).reference_branch;
            let original = packets[0].binding["commit"]
                .as_str()
                .ok_or_else(|| error("Missing candidate commit"))?
                .to_owned();
            let mut successors = Vec::new();
            let base = repair_handoff::reconcile_task_from(
                root,
                &mut next,
                &branch,
                Some(&original),
                None,
                |base| {
                    // Persist every successor before Git moves the retained branch.
                    for (packet, reference) in packets.iter_mut().zip(refs.iter()) {
                        packet.advance_candidate(&reference.id, base);
                        successors.push(packets::save(root, packet)?);
                    }
                    Ok(())
                },
            )?;
            for (reference, id) in refs.iter_mut().zip(successors) {
                reference.id = id;
            }
            for packet in &packets {
                verify_binding(root, prd, &next, packet)?;
            }
            if !observe_all(&mut Batch::default(), root, &next, &packets, refs) {
                return Ok(false);
            }
            next.task_runtime.extra.insert(
                repair_handoff::RESUME_KEY.into(),
                json!({"base":base,"evidence":refs.iter().map(|r| &r.id).collect::<Vec<_>>()}),
            );
            crate::session_store::checkpoints::recovery::ensure_task_ready(root, &next.id)?;
        }
    }
    for packet in &packets {
        verify_binding(root, prd, &next, packet)?;
    }
    let decision_index = packets.iter().position(|p| p.proposal.decision.is_some());
    let index = decision_index.unwrap_or(0);
    let p = &packets[index].proposal;
    if p.phase == "merge" {
        dm::merge_ready(root, &next.id)?
    }
    if let Some(decision) = &p.decision {
        let head = packets[index].binding["commit"]
            .as_str()
            .ok_or_else(|| error("Missing candidate commit"))?;
        if next.has_worktree_attached() {
            let branch = CoordinatorConfigResolved::resolve(config).reference_branch;
            if !crate::git::merge_base_is_ancestor(root, &format!("refs/heads/{branch}"), head)? {
                return Err(error("The retained candidate needs reconciliation with its reference branch before this decision can resume"));
            }
        }
        let evidence = refs
            .iter()
            .map(|r| format!("{}: {}", r.id, r.last.as_ref().expect("observed").detail))
            .collect::<Vec<_>>()
            .join("; ");
        dm::Store::open(root)?.record_observed_condition(
            decision,
            &next.id,
            &p.criterion,
            &refs[index].id,
            &evidence,
            head,
        )?;
        // Native decision sync rechecks all other decisions and reconciles the exact retained phase.
    } else {
        if let Some(block) = &next.blocked_on_external {
            next.task_runtime.external_block_resolution = Some(ExternalBlockResolution {
                block_digest: Some(dm::digest(block)),
                evidence: refs
                    .iter()
                    .map(|r| format!("{}: {}", r.id, r.last.as_ref().expect("observed").detail))
                    .collect::<Vec<_>>()
                    .join("; "),
                resolved_at: helpers::now_iso_coordinator(),
                block_reason: block.reason.clone(),
                tracking_id: block.tracking_id.clone(),
            });
        }
        let workflow = retained_reconciliation::resume_state(root, &mut next);
        next.set_workflow_state(workflow);
        let rt = &mut next.task_runtime;
        rt.set_status(RuntimeStatus::Idle);
        rt.pid = None;
        rt.last_error = None;
        rt.clear_last_error_details();
        *task = next;
    }
    Ok(true)
}

pub fn replay_at_startup(
    root: &Path,
    prd: &Path,
    config: Option<&CoordinatorConfig>,
    env: &CoordinatorEnvConfig,
) -> Result<()> {
    let _unblock = crate::fs_lock::AdvisoryLock::acquire(
        &root.join(".macc/state/unblock.lock"),
        Duration::ZERO,
        "replay retained task checks",
    )?;
    let args = packets::storage_args(config, env);
    let original = state::coordinator_state_registry_load(root, &args)?;
    let mut registry = TaskRegistry::from_value(&original)?;
    if let Some(cfg) = config.filter(|c| !c.prd_files.is_empty()) {
        crate::prd_queue::replay_parked(root, prd, cfg, |path, saved| {
            sweep(root, path, config, saved, true).map(|(checked, _)| checked)
        })?;
    }
    let (checked, released) = sweep(root, prd, config, &mut registry, false)?;
    if checked {
        // SQLite synthesizes a read timestamp for legacy snapshots. Crossing
        // a second during observation does not constitute a registry edit.
        let mut current = state::coordinator_state_registry_load(root, &args)?;
        let mut original = original;
        for value in [&mut current, &mut original] {
            if let Some(fields) = value.as_object_mut() {
                fields.remove("updated_at");
            }
        }
        if current != original {
            return Err(error("The task registry changed during replay. Restart to check the current block and phase"));
        }
        // The receipt is durable even if decision sync later fails or is interrupted.
        if !released.is_empty() {
            crate::coordinator::task_selector::reconcile_task_blocks(
                &mut registry,
                &helpers::now_iso_coordinator(),
            );
        }
        state::coordinator_state_registry_save(root, &args, &registry.to_value()?)?;
    }
    if !released.is_empty() {
        // Decision recovery can change the root again after the receipt.
        dm::sync(root, prd, &mut registry)?;
        super::wake::record(root, prd, config, &mut registry, &released)?;
        state::coordinator_state_registry_save(root, &args, &registry.to_value()?)?;
    }
    Ok(())
}

fn sweep(
    root: &Path,
    prd: &Path,
    config: Option<&CoordinatorConfig>,
    registry: &mut TaskRegistry,
    parked: bool,
) -> Result<(bool, Vec<String>)> {
    let mut batch = Batch::default();
    let mut checked = false;
    let mut released = Vec::new();
    let first = registry.tasks.len();
    let mut cursor = 0;
    loop {
        let initial = cursor < first;
        let index = if initial {
            let i = cursor;
            cursor += 1;
            i
        } else if let Some(i) = batch.retry.pop_first() {
            i
        } else {
            break;
        };
        let task = &mut registry.tasks[index];
        if task.manual_review_held() || task.state != "blocked" {
            continue;
        }
        if !parked {
            match dm::recover_objection(root, task) {
                Ok(true) => {
                    checked = true;
                    released.push(task.id.clone());
                    continue;
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(task=%task.id,error=%e,"Cannot restore retained review objection");
                    continue;
                }
            }
        }
        let mut decision = None;
        if let Some(id) = crate::coordinator::phase_diagnostics::decision_wait_id(task) {
            match dm::Store::open(root).and_then(|store| store.decision(id).map(|d| (store, d))) {
                Ok(pair) => decision = Some(pair),
                Err(error) => {
                    tracing::warn!(task=%task.id, %error, "Cannot inspect retained decision");
                    continue;
                }
            }
        }
        if parked {
            if let Some((_, current)) = &decision {
                if !matches!(
                    current.status.as_str(),
                    "blocked_external" | "pending_human"
                ) || current.request.task_id != task.id
                    || registry
                        .extra
                        .get("decision_plan_id")
                        .and_then(|v| v.as_str())
                        != Some(current.plan_id.as_str())
                {
                    continue;
                }
            } else if task.task_runtime.last_error_code.as_deref() != Some("E904") {
                continue;
            }
        }
        let refreshed = match decision {
            Some((mut store, d)) => super::response::refresh(root, prd, task, &mut store, &d),
            None => Ok(None),
        };
        let mut references = match refreshed {
            Ok(Some(refs)) => {
                checked = true;
                task.task_runtime.resume_checks.clone_from(&refs);
                refs
            }
            Ok(None) => task.task_runtime.resume_checks.clone(),
            Err(e) => {
                tracing::warn!(task=%task.id,error=%e,"Cannot refresh supervised prerequisite");
                continue;
            }
        };
        if !references
            .iter()
            .any(|r| r.category == Category::TechnicalCondition)
        {
            continue;
        }
        batch.consumer = initial.then_some(index);
        match check_task(&mut batch, root, prd, config, task, &mut references, parked) {
            Ok(true) => released.push(task.id.clone()),
            Ok(false) => {}
            Err(error) => {
                for reference in &mut references {
                    if reference.category == Category::TechnicalCondition {
                        reference.last = Some(Outcome {
                            status: Status::Error,
                            detail: error.to_string(),
                        });
                        reference.checked_at = Some(helpers::now_iso_coordinator());
                        reference.observation_sha256 = None;
                    }
                }
            }
        }
        checked = true;
        for reference in &references {
            let Some(outcome) = &reference.last else {
                continue;
            };
            if outcome.status != Status::Ready
                && task.task_runtime.resume_checks.iter().any(|old| {
                    old.id == reference.id
                        && old.last == reference.last
                        && old.observation_sha256 == reference.observation_sha256
                })
            {
                continue;
            }
            helpers::append_coordinator_event_with_severity(
                root,
                EventKind::ResumeCheck,
                &task.id,
                &reference.phase,
                outcome.status.label(),
                &format!(
                    "{} (observation {}): {}",
                    reference.id,
                    reference
                        .observation_sha256
                        .as_deref()
                        .unwrap_or("unavailable"),
                    outcome.detail
                ),
                if outcome.status == Status::Error {
                    "warning"
                } else {
                    "info"
                },
            )?;
        }
        task.task_runtime.resume_checks = references;
    }
    Ok((checked, released))
}

#[test]
fn shared_reading_is_confined_to_candidate_and_batch() {
    let dir = tempfile::tempdir().unwrap();
    let source = super::Source::TextFile {
        path: "report.txt".into(),
    };
    let file = dir.path().join("report.txt");
    let read = |batch: &mut Batch, commit: &str| {
        let observations::Reading::Observed(v) = batch
            .collect(
                &source,
                dir.path(),
                &json!(commit),
                Instant::now() + Duration::from_secs(3),
            )
            .unwrap()
        else {
            panic!()
        };
        v
    };
    let mut batch = Batch::default();
    std::fs::write(&file, "first").unwrap();
    assert_eq!(read(&mut batch, "a"), "first");
    std::fs::write(&file, "next").unwrap();
    assert_eq!(read(&mut batch, "a"), "first");
    assert_eq!(read(&mut batch, "b"), "next");
    assert_eq!(read(&mut Batch::default(), "a"), "next");
}

#[test]
fn recovery_notifies_only_earlier_consumers_of_the_same_input() {
    let dir = tempfile::tempdir().unwrap();
    let mut batch = Batch::default();
    let mut sample = |index, commit: &str, ready| {
        batch.consumer = Some(index);
        batch
            .collect(
                &super::Source::PathInfo {
                    path: "artifact".into(),
                },
                dir.path(),
                &json!(commit),
                Instant::now() + Duration::from_secs(3),
            )
            .unwrap();
        batch.finish(ready);
    };
    sample(0, "same", false);
    sample(1, "different", false);
    sample(2, "same", true);
    assert_eq!(batch.retry.into_iter().collect::<Vec<_>>(), [0]);
}
