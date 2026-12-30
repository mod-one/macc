//! Recover queue position from matching registry, archived series and decision plan.
//! Caller holds the queue lock until the cursor and registry agree.
use super::*;
use crate::config::{CoordinatorConfig, CoordinatorConfigResolved};
use crate::coordinator::EventKind;
use crate::coordinator::{decisions, model::TaskRegistry};
use crate::session_store::checkpoints::recovery as checkpoints;
use std::collections::BTreeSet;

pub(crate) fn align_locked(
    root: &Path,
    cfg: &CoordinatorConfig,
    selected: Option<&str>,
) -> Result<()> {
    let mut current = load(root)?;
    let registry = transition::registry(root, cfg)?;
    if current.entries.is_empty() || registry.tasks.is_empty() {
        return Ok(());
    }
    let open: Vec<_> = registry
        .tasks
        .iter()
        .filter(|t| !delivery::finished(t))
        .collect();
    if open.is_empty() {
        return Ok(());
    }
    let entries = validate(root, &cfg.prd_files)?;
    if current.entries != entries {
        if cfg.decisions.as_ref().is_some_and(|p| p.enabled)
            && current
                .entries
                .get(current.next)
                .zip(entries.get(current.next))
                .is_some_and(|(old, new)| {
                    old.path == new.path
                        && old.fingerprint != new.fingerprint
                        && open.iter().all(|task| old.task_ids.contains(&task.id))
                })
        {
            if let Err(drift @ crate::MaccError::PrdPlanDrift { .. }) =
                decisions::read_active_plan(root)
            {
                return Err(drift);
            }
        }
        return Err(changed_error(&current.entries, &entries));
    }
    if let Some(entry) = current
        .entries
        .get(current.next)
        .filter(|e| open.iter().all(|t| e.task_ids.contains(&t.id)))
    {
        if selected.is_some_and(|path| path != entry.path) {
            return Err(invalid(format!(
                "Retained work belongs to {}. Use `macc coordinator resume`.",
                entry.path
            )));
        }
        return Ok(());
    }
    let history = root.join(".macc/state/prd-queue-history");
    let mut candidates = BTreeSet::new();
    if history.try_exists().map_err(|e| invalid(e.to_string()))? {
        for dir in std::fs::read_dir(&history).map_err(|e| invalid(e.to_string()))? {
            let dir = dir.map_err(|e| invalid(e.to_string()))?.path();
            if !dir.join("transition.json").is_file() {
                continue;
            } // incomplete archive
            let old: Progress = serde_json::from_slice(&read(&dir.join("progress.json"))?)
                .map_err(|e| invalid(e.to_string()))?;
            let Some(entry) = old.entries.get(old.next) else {
                continue;
            };
            if old.entries != entries
                || !registry
                    .tasks
                    .iter()
                    .all(|t| entry.task_ids.contains(&t.id))
            {
                continue;
            }
            let archived: TaskRegistry = serde_json::from_slice(&read(&dir.join("registry.json"))?)
                .map_err(|e| invalid(e.to_string()))?;
            if !open.iter().all(|task| {
                archived.find_task(&task.id).is_some_and(|old| {
                    old.task_runtime.run_id == task.task_runtime.run_id
                        && old.task_runtime.claim_id == task.task_runtime.claim_id
                        && old
                            .branch()
                            .zip(task.branch())
                            .is_none_or(|(old, new)| old == new)
                })
            }) {
                continue;
            }
            // Restoring the cursor also restores dependency credit for every prior PRD.
            let mut delivered = true;
            for (index, before) in entries.iter().take(old.next).enumerate() {
                let proof = dir.join(format!("prd-queue-completed-{index}.json"));
                if !proof.try_exists().map_err(|e| invalid(e.to_string()))? {
                    delivered = false;
                    break;
                }
                let evidence: TaskRegistry = serde_json::from_slice(&read(&proof)?)
                    .map_err(|e| invalid(format!("{}: {e}", proof.display())))?;
                if !incomplete_tasks(before, &evidence).is_empty() {
                    delivered = false;
                    break;
                }
            }
            if delivered {
                candidates.insert(old.next);
            }
        }
    }
    if cfg.decisions.as_ref().is_some_and(|p| p.enabled) {
        let store = decisions::Store::inspect_registered(root)?
            .ok_or_else(|| invalid("Missing durable decision plan for queue recovery"))?;
        let plans = store.plans()?;
        let reference = CoordinatorConfigResolved::resolve(Some(cfg)).reference_branch;
        let mut confirmed = BTreeSet::new();
        for i in candidates {
            let matches: Vec<_> = plans
                .iter()
                .filter(|p| {
                    registry
                        .extra
                        .get("decision_plan_id")
                        .and_then(|id| id.as_str())
                        .is_none_or(|id| id == p.id)
                        && p.source == entries[i].path
                        && p.reference_branch == reference
                        && open.iter().all(|t| {
                            t.task_runtime
                                .extra
                                .get("decision_context")
                                .and_then(|ctx| ctx["plan_id"].as_str())
                                .is_none_or(|id| id == p.id)
                        })
                })
                .collect();
            if let [plan] = matches.as_slice() {
                if store.projection_diff(root, plan)?["changed"] == false {
                    confirmed.insert(i);
                }
            }
        }
        candidates = confirmed;
    }
    let options = candidates
        .iter()
        .map(|i| entries[*i].path.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(path) = selected {
        candidates.retain(|i| entries[*i].path == path);
    }
    if candidates.len() != 1 {
        return Err(invalid(format!("{}: cannot identify one matching archived PRD. Verified candidates: [{}]. Select a listed PRD with `macc coordinator --prd PATH resume`; if none match, inspect queue history.",transition::CODE,options)));
    }
    let index = *candidates.first().unwrap();
    let message = format!(
        "Restored queue position from {} to {}/{} ({}) using retained tasks and archived progress",
        current.next + 1,
        index + 1,
        entries.len(),
        entries[index].path
    );
    current.next = index;
    current.status = "ready".into();
    current.reason = None;
    save(root, &current)?;
    crate::coordinator::helpers::append_coordinator_event_with_severity(
        root,
        EventKind::PrdQueueRecovered,
        "-",
        "resume",
        "ready",
        &message,
        "info",
    )?;
    Ok(())
}

use crate::{fs_lock::AdvisoryLock, ProjectPaths};
use std::time::Duration;
mod projection;
mod wake;
pub(crate) use projection::reconcile_projected_wake;
pub use wake::wake_after_decision;
use wake::Wake;
pub(crate) use wake::{
    arm_blocked_run, arm_observed_release, arm_publication_wait, cancel_wait, wake_after_answer,
};

fn running_pid(paths: &ProjectPaths) -> Result<Option<u32>> {
    if let Some(pid) = crate::engine::active_coordinator_pid(paths) {
        return Ok(Some(pid));
    }
    Ok(
        crate::coordinator::managed_command_registry::get_managed_command(paths, "run")?
            .filter(|r| crate::coordinator::helpers::is_pid_running(r.pid.into()))
            .map(|r| r.pid as u32),
    )
}

fn running(paths: &ProjectPaths) -> Result<bool> {
    Ok(running_pid(paths)?.is_some())
}

pub(crate) fn live_resume_status(
    paths: &ProjectPaths,
    cfg: Option<&CoordinatorConfig>,
) -> Result<Option<String>> {
    let Some(pid) = running_pid(paths)? else {
        return Ok(None);
    };
    let mut message =
        String::from("Coordinator already running. Resume signal applied to the existing run.");
    if let Some(cfg) = cfg {
        super::resume_checkpoint::preview_live(paths, &transition::registry(&paths.root, cfg)?)?;
        if crate::service::supervisor_launch::resume_enabled(paths, cfg)? {
            match crate::service::supervisor_launch::attach(&paths.root, pid) {
                Ok(()) => message.push_str(" Supervisor attached."),
                Err(error) => message.push_str(&format!(" Supervisor attachment failed: {error}")),
            }
        }
    }
    Ok(Some(message))
}

/// Single-file projects have no queue cursor or decision wake ticket.
pub fn wake_observed_single(paths: &ProjectPaths) -> Result<Option<String>> {
    if running(paths)? {
        return Ok(None);
    }
    let Some(launch) = AdvisoryLock::try_acquire(
        &paths.macc_dir.join("state/supervisor-intervention.lock"),
        "resume observed condition",
    )?
    else {
        return Ok(None);
    };
    let canonical = crate::load_canonical_config(&paths.config_path)?;
    if !canonical
        .automation
        .supervisor
        .unwrap_or_default()
        .auto_restart
        || !canonical
            .automation
            .coordinator
            .as_ref()
            .is_none_or(|cfg| cfg.prd_files.is_empty())
        || running(paths)?
    {
        return Ok(None);
    }
    let config = canonical.automation.coordinator.unwrap_or_default();
    let registry = transition::registry(&paths.root, &config)?;
    if !crate::coordinator::resume_check::wake::ready(&paths.root, &config, &registry)? {
        return Ok(None);
    }
    decisions::check_applied_response_launch(&paths.root)?;
    let (startup, supervision) = start_recovered(paths, &config, launch)?;
    Ok(Some(format!("{startup}{supervision}")))
}

pub fn stopped(paths: &ProjectPaths, selected: Option<&str>) -> Result<Option<String>> {
    if !running(paths)? {
        decisions::recover_target_publications(&paths.root)?;
    }
    let outcome = resume_queue(paths, selected, None)?;
    // An answer may have committed just before the wait ticket was persisted.
    if outcome.is_some()
        && Wake::load(&paths.root)?.is_some_and(|ticket| !ticket.operator_requested)
    {
        if let Some(observed) = wake_after_decision(&paths.root)? {
            return Ok(Some(observed));
        }
    }
    if outcome.is_none() {
        return resume_single_worker(paths, selected);
    }
    Ok(outcome)
}

fn retained_checkpoint(task: &crate::coordinator::model::Task) -> bool {
    if task.manual_review_held() {
        return false;
    }
    use crate::coordinator::phase_diagnostics;
    phase_diagnostics::retained_phase_precondition(task)
        && phase_diagnostics::checkpoint_drift(task)
        && !phase_diagnostics::context_refresh_blocked(task)
        && task.blocked_on_external.is_none()
        && task.task_runtime.pid.is_none()
        && matches!(
            task.task_runtime.current_phase.as_deref(),
            Some("fix" | "test" | "testing" | "review")
        )
}

fn recover_workers(
    paths: &ProjectPaths,
    cfg: &CoordinatorConfig,
    registry: &TaskRegistry,
    position: &str,
    manual: bool,
) -> Result<Vec<String>> {
    let reader = crate::coordinator_storage::CoordinatorReader::for_project(paths)?;
    let mut recoverable = Vec::new();
    // A resumed phase does not go through the dev dispatcher. Use the same
    // ownership, decision and final checkpoint checks as the supervisor.
    for task in registry
        .tasks
        .iter()
        .filter(|t| manual && retained_checkpoint(t))
    {
        if !checkpoints::has_task_checkpoint(&paths.root, &task.id)? {
            continue;
        }
        let mut request = crate::coordinator::control::Request::new(
            task,
            "Resume retained phase after checkpoint reconciliation",
        )?;
        request.restart_only = true;
        crate::service::coordinator_workflow::submit_unblock_request(
            paths,
            Some(cfg),
            &Default::default(),
            &request,
        )?;
        recoverable.push(format!(
            "{} · retained {} checkpoint reconciled",
            task.id,
            task.task_runtime
                .current_phase
                .as_deref()
                .unwrap_or_default()
        ));
    }
    for task in registry
        .tasks
        .iter()
        .filter(|task| checkpoints::prelaunch_block(task))
    {
        let result = checkpoints::recover_prelaunch(&paths.root, task);
        // A later validation can still block after correcting a stale worker binding.
        let current = reader.registry()?;
        let current = current.find_task(&task.id).unwrap_or(task);
        let mut lines = vec![task.id.clone()];
        if let Some(summary) = current.retained_attempt_summary() {
            lines.push(summary);
        }
        if let Some(exp) = reader.performer_result(current)? {
            lines.push(format!("Performer result: {exp}"));
        }
        if let Err(e) = result {
            lines.push(format!("Recovery blocked: {e}"));
            return Err(invalid(format!("{position} · {}", lines.join("\n"))));
        }
        recoverable.push(lines.join("\n"));
    }
    Ok(recoverable)
}

fn start_recovered(
    paths: &ProjectPaths,
    cfg: &CoordinatorConfig,
    launch: AdvisoryLock,
) -> Result<(String, String)> {
    let supervised = crate::service::supervisor_launch::resume_enabled(paths, cfg)?;
    let pid = crate::service::coordinator::coordinator_restart_after_intervention(
        paths,
        Some(cfg),
        &launch,
    )?;
    // The new run consumes its wake before dispatch. Clearing it here could
    // erase a fresh wait recorded by a child that already stopped again.
    drop(launch);
    let supervision = if supervised {
        match crate::service::supervisor_launch::attach(&paths.root, pid as u32) {
            Ok(()) => "Supervisor attached.".to_string(),
            Err(error) => format!("Supervisor attachment failed: {error}"),
        }
    } else {
        "Supervision was not requested.".into()
    };
    let startup =
        crate::service::coordinator_readiness::observe_resume(paths, pid, Duration::from_secs(3))?;
    Ok((startup, supervision))
}

fn resume_single_worker(paths: &ProjectPaths, selected: Option<&str>) -> Result<Option<String>> {
    if !paths.config_path.is_file() || running(paths)? {
        return Ok(None);
    }
    let cfg = crate::load_canonical_config(&paths.config_path)?
        .automation
        .coordinator
        .unwrap_or_default();
    if !cfg.prd_files.is_empty() {
        return Ok(None);
    }
    let reader = crate::coordinator_storage::CoordinatorReader::configured(
        paths,
        Some(&cfg),
        &Default::default(),
    )?;
    let pending = |registry: &TaskRegistry| {
        registry.tasks.iter().any(|t| {
            checkpoints::prelaunch_block(t)
                || checkpoints::queued_prelaunch(t)
                || retained_checkpoint(t)
        })
    };
    if !pending(&reader.registry()?) {
        return Ok(None);
    }
    let launch = AdvisoryLock::acquire(
        &paths.macc_dir.join("state/supervisor-intervention.lock"),
        Duration::from_secs(2),
        "resume retained worker",
    )?;
    let registry = reader.registry()?;
    if running(paths)? || !pending(&registry) {
        return Ok(None);
    }
    let prd = super::active_path(&paths.root, Some(&cfg), None)?;
    if selected.is_some_and(|path| {
        !crate::coordinator::worktree_roles::same_path(&paths.root.join(path), &prd)
    }) {
        return Err(invalid(format!(
            "The retained run uses {}; select the matching PRD before resuming.",
            prd.display()
        )));
    }
    for task in registry.tasks.iter().filter(|t| {
        checkpoints::prelaunch_block(t)
            || checkpoints::queued_prelaunch(t)
            || retained_checkpoint(t)
    }) {
        if let Some(recorded) = task
            .task_runtime
            .extra
            .get("checkpoint_prd_file")
            .and_then(|v| v.as_str())
        {
            if !crate::coordinator::worktree_roles::same_path(&paths.root.join(recorded), &prd) {
                return Err(invalid(format!(
                    "{} retains work from {recorded}; select that PRD before resuming.",
                    task.id
                )));
            }
        }
    }
    let messages =
        recover_workers(paths, &cfg, &registry, &prd.display().to_string(), true)?.join("\n");
    crate::coordinator::state_runtime::clear_coordinator_pause_file(&paths.root)?;
    let (startup, supervision) = start_recovered(paths, &cfg, launch)?;
    Ok(Some(
        format!("{} · {startup}\n{supervision}\n{messages}", prd.display())
            .trim_end()
            .into(),
    ))
}

fn resume_queue(
    paths: &ProjectPaths,
    selected: Option<&str>,
    wake: Option<&Wake>,
) -> Result<Option<String>> {
    if !state_path(&paths.root).is_file() || running(paths)? {
        return Ok(None);
    }
    let config = crate::load_canonical_config(&paths.config_path)?;
    let Some(cfg) = config
        .automation
        .coordinator
        .as_ref()
        .filter(|c| !c.prd_files.is_empty())
    else {
        return Ok(None);
    };
    let launch = match AdvisoryLock::acquire(
        &paths.root.join(".macc/state/supervisor-intervention.lock"),
        Duration::from_secs(2),
        "resume stopped queue",
    ) {
        Ok(lock) => lock,
        Err(crate::MaccError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::TimedOut =>
        {
            if running(paths)? {
                return Ok(None);
            }
            if wake.is_some() {
                return Ok(None);
            } // durable wake will be retried
            if selected.is_none()
                && crate::supervisor::instance::Instance::running(&paths.root)?.is_some()
            {
                let _queue = AdvisoryLock::acquire(
                    &paths.root.join(".macc/state/prd-queue.lock"),
                    Duration::from_secs(2),
                    "queue resume request",
                )?;
                if running(paths)? {
                    return Ok(None);
                }
                super::resume_checkpoint::preview_live(
                    paths,
                    &transition::registry(&paths.root, cfg)?,
                )?;
                let progress = load(&paths.root)?;
                if let Some(entry) = progress.entries.get(progress.next) {
                    Wake {
                        entry: entry.clone(),
                        reference: CoordinatorConfigResolved::resolve(Some(cfg)).reference_branch,
                        decisions: Default::default(),
                        operator_requested: true,
                        projection: None,
                    }
                    .save(paths)?;
                    return Ok(Some("Resume queued. The supervisor will process it after the current intervention.".into()));
                }
            }
            return Err(invalid(
                "Another recovery is in progress. Retry macc coordinator resume when it finishes.",
            ));
        }
        Err(error) => return Err(error),
    };
    if running(paths)? {
        return Ok(None);
    }
    let queue = AdvisoryLock::acquire(
        &paths.root.join(".macc/state/prd-queue.lock"),
        Duration::from_secs(2),
        "recover stopped queue",
    )?;
    if let Some(expected) = wake {
        let progress = load(&paths.root)?;
        if Wake::load(&paths.root)?.as_ref() != Some(expected)
            || CoordinatorConfigResolved::resolve(Some(cfg)).reference_branch != expected.reference
            || progress.entries.get(progress.next) != Some(&expected.entry)
            || !projection::projection_acknowledged(&paths.root, expected)?
        {
            return Ok(None);
        }
        // Preserve the durable wake while an unrelated edit blocks startup.
        // The supervisor can recheck Git at its next tick without launching a child.
        use crate::coordinator::preflight;
        let policy = CoordinatorConfigResolved::resolve(Some(cfg)).reference_branch_preflight;
        if policy.enabled && policy.dirty_policy == preflight::DirtyReferencePolicy::Block {
            let report = preflight::inspect_reference_branch_preflight(
                &paths.root,
                &expected.reference,
                &policy,
            )
            .map_err(|e| invalid(e.to_string()))?;
            if report.status == preflight::ReferencePreflightStatus::Dirty {
                return Err(invalid(preflight::format_report_cli(&report)));
            }
        }
        if expected.operator_requested {
            cancel_wait(&paths.root)?;
        }
    }
    let mut interrupted = load(&paths.root)?;
    continuity::finish_switch(paths, cfg, &mut interrupted)?;
    let previous = interrupted.next;
    align_locked(&paths.root, cfg, selected)?;
    let progress = load(&paths.root)?;
    let Some(entry) = progress.entries.get(progress.next) else {
        return Ok(Some("No remaining PRD in this queue.".into()));
    };
    let position = format!(
        "{}PRD {}/{} ({})",
        if progress.next != previous {
            "Restored "
        } else {
            ""
        },
        progress.next + 1,
        progress.entries.len(),
        entry.path
    );
    let mut registry = transition::registry(&paths.root, cfg)?;
    let reference = CoordinatorConfigResolved::resolve(Some(cfg)).reference_branch;
    let mut args = Default::default();
    crate::service::coordinator_workflow::apply_storage_mode_args(
        &mut args,
        &Default::default(),
        Some(cfg),
    );
    let mut recoverable = recover_workers(
        paths,
        cfg,
        &registry,
        &position,
        wake.is_none_or(|w| w.operator_requested),
    )?;
    if !recoverable.is_empty() {
        registry = transition::registry(&paths.root, cfg)?;
    }
    recoverable.extend(super::resume_checkpoint::inspect(
        paths, &registry, &args, &position,
    )?);
    let waits = super::manual_delivery::reconcile(paths, &mut registry, cfg, &args)?;
    let automatic = config
        .automation
        .supervisor
        .unwrap_or_default()
        .auto_restart;
    let messages = recoverable
        .iter()
        .map(String::as_str)
        .chain(waits.iter().map(|(_, msg)| msg.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    if !automatic {
        cancel_wait(&paths.root)?;
    }
    if !waits.is_empty() && automatic {
        let ticket = Wake {
            entry: entry.clone(),
            reference,
            decisions: waits.iter().map(|(id, _)| id.clone()).collect(),
            operator_requested: false,
            projection: None,
        };
        ticket.save(paths)?;
    }
    if !waits.is_empty()
        && recoverable.is_empty()
        && !continuity::can_continue(&paths.root, cfg)?
        && wake.is_none_or(|w| w.operator_requested)
        && registry.tasks.iter().all(|t| {
            t.satisfies_dependants()
                || matches!(
                    t.state.as_str(),
                    "abandoned" | "blocked" | "pending_approval"
                )
        })
    {
        let next = if automatic {
            "MACC will resume when the decision allows further work."
        } else {
            "After resolving the decision, run `macc coordinator resume`."
        };
        return Ok(Some(format!("{position}\n{messages}\n{next}")));
    }
    crate::coordinator::state_runtime::clear_coordinator_pause_file(&paths.root)?;
    drop(queue);
    let (startup, supervision) = start_recovered(paths, cfg, launch)?;
    let actual = super::current(&paths.root, Some(cfg));
    let position = if actual.path != entry.path && !actual.completed {
        format!(
            "PRD {}/{} ({}) · {} remains open",
            actual.position, actual.total, actual.path, entry.path
        )
    } else {
        position
    };
    Ok(Some(
        format!("{position} · {startup}\n{supervision}\n{messages}")
            .trim_end()
            .into(),
    ))
}
