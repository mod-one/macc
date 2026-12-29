//! Production supervisor: canonical incidents, durable intervention and managed restart.
mod activity;
mod candidate;
mod checkpoint_recovery;
mod compliance_review;
mod decision_budget_recovery;
mod external_verification;
#[cfg(test)]
mod idempotence_tests;
mod output_protocol_recovery;
mod owner_wait;
mod policy;
mod product_findings;
mod prompt;
mod recovery;
mod repair;
mod repair_changes;
mod repair_evidence;
mod replay;
mod report;
mod responses;
mod restart_observation;
mod resume_checks;
mod resume_observer;
mod review_protocol_recovery;
mod scope;
mod scoped_prd_recovery;
mod shutdown;
mod task_requeue;
mod validation_results;
mod watchdog;
mod worker_patch;
mod workspace;
use recovery::intervene;
pub use report::{record_failure, record_shutdown};
use report::{slug, write_json, write_report, Intervention};
pub(super) fn check_tool(
    root: &Path,
    canonical: &CanonicalConfig,
    config: &macc_core::supervisor::SupervisorConfig,
) -> Result<String> {
    use macc_core::service::preparation::runtime::Verification;
    let agent = tool::Agent::resolve(root, canonical, config)?;
    let checked = match agent.verify()? {
        Verification::NoProbe => "account and model unverified (no adapter probe)",
        Verification::Account => "account verified, model availability unverified",
        Verification::AccountAndModel => "account and model verified",
    };
    Ok(format!("{} · {} · {checked}", agent.id, agent.model))
}
pub(super) use shutdown::StopPolicy;
mod tool;
mod tool_pool;
use macc_core::config::CanonicalConfig;
use macc_core::coordinator_storage::{CoordinatorStoragePaths, SqliteStorage};
use macc_core::{MaccError, ProjectPaths, Result};
use serde_json::json;
use std::path::Path;
use std::time::Duration;

pub async fn run(
    paths: ProjectPaths,
    canonical: CanonicalConfig,
    policy: &StopPolicy,
    attached: bool,
    instance: &macc_core::supervisor::instance::Instance,
) -> Result<()> {
    tokio::select! {
        result = run_monitor(paths.clone(), canonical, policy) => result,
        result = shutdown::wait_for_operator_stop(policy, &paths, attached, instance) => result,
    }
}

async fn run_monitor(
    paths: ProjectPaths,
    canonical: CanonicalConfig,
    policy: &StopPolicy,
) -> Result<()> {
    let config = canonical.automation.supervisor.clone().unwrap_or_default();
    let mut observer = resume_observer::Observer::default();
    loop {
        match monitor(paths.clone(), policy, &mut observer).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                record_failure(&paths, &config, &error.to_string())?;
                eprintln!("Supervisor monitoring failed; retrying: {error}");
                tokio::time::sleep(Duration::from_secs(config.watchdog_interval_seconds.max(1)))
                    .await;
            }
        }
    }
}

async fn monitor(
    paths: ProjectPaths,
    policy: &StopPolicy,
    observer: &mut resume_observer::Observer,
) -> Result<()> {
    workspace::reconcile(&paths.root)?;
    let ledger_path = paths.root.join(".macc/state/supervisor-interventions.json");
    let mut ledger: policy::Ledger = if ledger_path.exists() {
        serde_json::from_str(
            &std::fs::read_to_string(&ledger_path).map_err(|e| io(&ledger_path, e))?,
        )
        .map_err(|e| {
            MaccError::Validation(format!("Invalid supervisor intervention ledger: {e}"))
        })?
    } else {
        policy::Ledger::default()
    };
    // Readiness precedes any pending work: an operator instruction can occupy
    // the first cycle with a long AI call, and launchers wait for this record.
    write_json(
        &paths.root.join(".macc/state/supervisor-health.json"),
        &json!({"checked_at":chrono::Utc::now().to_rfc3339(),"health":{"status":"starting"},"detail":"Supervisor started; processing pending work before the first health check"}),
    )?;
    let mut stall_observation = None;
    let mut publication_incident = None;
    let response_owner = responses::owner();
    let mut replay = replay::Schedule::default();
    loop {
        // Response reconciliation precedes wake/replay and does not require an incident.
        let response_processed = match responses::process_one(&paths, &response_owner).await {
            Ok(processed) => processed,
            Err(error) => {
                tracing::warn!(%error, "Supervisor response processing failed; watchdog continues");
                false
            }
        };
        let root = paths.root.clone();
        observer.tick(move || macc_core::coordinator::decisions::refresh_supervised_resume(&root));
        let canonical = macc_core::load_canonical_config(&paths.config_path)?;
        let config = canonical.automation.supervisor.clone().unwrap_or_default();
        let storage = CoordinatorStoragePaths::from_project_paths(&paths);
        let mut run = if storage.sqlite_path.exists() {
            SqliteStorage::new(storage).get_latest_coordinator_run()?
        } else {
            None
        };
        let stall_path = paths.root.join(".macc/log/supervisor/stall.json");
        if let Some(r) = run.as_mut() {
            if !macc_core::coordinator::helpers::is_pid_running(r.pid)
                && matches!(
                    r.status.as_str(),
                    "running" | "draining" | "stopped_by_user"
                )
            {
                if let Ok(raw) = std::fs::read_to_string(&stall_path) {
                    if let Ok(stall) = serde_json::from_str::<serde_json::Value>(&raw) {
                        if stall["run_id"].as_str() == Some(&r.run_id)
                            && stall["pid"].as_i64() == Some(r.pid)
                            && stall["epoch"].as_i64() == Some(r.epoch)
                        {
                            r.status = "crashed".into();
                            r.stop_reason = stall["reason"].as_str().map(str::to_owned);
                            SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths))
                                .upsert_coordinator_run(r)?;
                        }
                    }
                }
            }
        }
        let running = run.as_ref().is_some_and(|r| {
            matches!(r.status.as_str(), "running" | "draining")
                && macc_core::coordinator::helpers::is_pid_running(r.pid)
        });
        let coordinator = canonical.automation.coordinator.as_ref();
        // Native wakes must honor the same stop as the repair/restart path.
        let stopped = !running && policy.requested(&paths)?;
        let wake_due = !stopped
            && match replay.poll(
                &paths,
                coordinator,
                run.as_ref(),
                running,
                response_processed,
            ) {
                Ok(checked) => checked,
                Err(error) => {
                    tracing::warn!(%error,"Deferred supervisor resume checks");
                    false
                }
            };
        if !running && !stopped {
            if wake_due
                && config.auto_restart
                && coordinator.is_none_or(|cfg| cfg.prd_files.is_empty())
            {
                match macc_core::prd_queue::recovery::wake_observed_single(&paths) {
                    Ok(Some(message)) => {
                        tracing::info!(%message,"Observed prerequisite wake");
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => tracing::warn!(%error,"Deferred single-file wake"),
                }
            }
            match macc_core::prd_queue::recovery::wake_after_decision(&paths.root) {
                Ok(Some(message)) => {
                    tracing::info!(%message, "Decision wake");
                    continue;
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(%error,"Deferred coordinator resume"),
            }
        }
        if watchdog::inspect(
            &paths,
            run.as_ref().filter(|_| running),
            config.log_analysis_window_seconds,
            &mut stall_observation,
        )? {
            continue; // Re-read the stopped run before reporting health or intervening.
        }
        let (status, reason) = if running {
            ("healthy", None)
        } else if let Some(cfg) = canonical
            .automation
            .coordinator
            .as_ref()
            .filter(|c| !c.prd_files.is_empty())
        {
            match macc_core::prd_queue::load(&paths.root) {
                Ok(queue) if queue.matches_config(cfg) => (queue.idle_health(), queue.reason),
                Ok(_) => (
                    "waiting",
                    Some("The configured PRD queue has not started.".into()),
                ),
                Err(error) => (
                    "blocked",
                    Some(format!("Cannot read PRD queue progress: {error}")),
                ),
            }
        } else if run
            .as_ref()
            .is_some_and(|r| r.status == "completed" || r.status == "success")
        {
            ("completed", None)
        } else {
            ("waiting", None)
        };
        write_json(
            &paths.root.join(".macc/state/supervisor-health.json"),
            &json!({"checked_at":chrono::Utc::now().to_rfc3339(),"health":{"status":status},"detail":reason,"coordinator_pid":run.as_ref().map(|r|r.pid),"tool":config.tool.as_ref().or(canonical.tools.enabled.first()),"last_intervention":ledger.last_status}),
        )?;
        if status == "completed" {
            ledger.attempts = 0;
            write_json(
                &ledger_path,
                &serde_json::to_value(&ledger).map_err(|e| MaccError::Validation(e.to_string()))?,
            )?;
        }
        // Managed wrapper may be alive after a short terminal state update; wait until all run processes exited.
        let managed =
            macc_core::coordinator::managed_command_registry::list_managed_commands(&paths)?;
        let managed_running = managed
            .iter()
            .any(|r| macc_core::coordinator::helpers::is_pid_running(r.pid as i64));
        if !running && !managed_running {
            if let Some(incident) =
                candidate::inspect(&paths, canonical.automation.coordinator.as_ref())?
            {
                // A previous binary may already have escalated the incident before
                // creating a wake ticket. Replay native publications independently
                // of the ledger's AI diagnosis/restart budget.
                if publication_incident.as_ref() != Some(&incident.id)
                    && incident
                        .tasks
                        .iter()
                        .any(|task| task.task_runtime.last_error_code.as_deref() == Some("E903"))
                {
                    macc_core::coordinator::decisions::recover_target_publications(&paths.root)?;
                    publication_incident = Some(incident.id.clone());
                }
                let now = chrono::Utc::now().timestamp();
                let context = policy::context(&paths, &incident, &canonical, now)?;
                let completed = ledger.completed.contains(&incident.id);
                let retry_request = paths.root.join(".macc/state/supervisor-retry-request.json");
                if !retry_request.exists() && !ledger.incidents.contains_key(&incident.id) {
                    if let Some(previous) =
                        policy::restore_previous(&paths, &incident, &context, now)
                    {
                        ledger.incidents.insert(incident.id.clone(), previous);
                        write_json(
                            &ledger_path,
                            &serde_json::to_value(&ledger)
                                .map_err(|e| MaccError::Validation(e.to_string()))?,
                        )?;
                    }
                }
                let pending = ledger.incidents.entry(incident.id.clone()).or_default();
                if !completed
                    && policy::ready(
                        &paths.root,
                        pending,
                        context,
                        now,
                        config.max_restart_attempts,
                    )
                {
                    let Some(_lock) = macc_core::fs_lock::AdvisoryLock::try_acquire(
                        &paths.root.join(".macc/state/supervisor-intervention.lock"),
                        "supervisor intervention",
                    )?
                    else {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    };
                    if macc_core::coordinator::managed_command_registry::get_managed_command(
                        &paths, "run",
                    )?
                    .is_some_and(|r| macc_core::coordinator::helpers::is_pid_running(r.pid.into()))
                    {
                        continue;
                    }
                    if retry_request.exists() {
                        policy.record_retry(&mut pending.trigger);
                    }
                    pending.attempts += 1;
                    let prefix = format!("{}-attempt-", slug(&incident.id));
                    let previous = std::fs::read_dir(paths.root.join(".macc/log/supervisor"))
                        .ok()
                        .into_iter()
                        .flatten()
                        .filter_map(|entry| entry.ok())
                        .filter_map(|entry| {
                            entry
                                .file_name()
                                .to_str()
                                .and_then(|name| name.strip_prefix(&prefix))
                                .and_then(|value| value.parse::<u32>().ok())
                        })
                        .max()
                        .unwrap_or(0);
                    pending.sequence = pending.sequence.max(previous) + 1;
                    let attempt = pending.sequence;
                    let cached = pending.diagnosis.clone();
                    let trigger = pending.trigger.clone();
                    ledger.attempts = attempt;
                    write_json(
                        &ledger_path,
                        &serde_json::to_value(&ledger)
                            .map_err(|e| MaccError::Validation(e.to_string()))?,
                    )?;
                    if retry_request.exists() {
                        std::fs::remove_file(&retry_request).map_err(|e| io(&retry_request, e))?;
                    }
                    let dir = paths
                        .root
                        .join(".macc/log/supervisor")
                        .join(format!("{}-attempt-{attempt}", slug(&incident.id)));
                    write_json(&dir.join("trigger.json"), &trigger)?;
                    let mut report = Intervention {
                        log_dir: Some(dir.clone()),
                        incident,
                        attempt,
                        status: "detected".into(),
                        tool: None,
                        model: None,
                        effort: None,
                        diagnosis: cached,
                        worktree: None,
                        worktree_cleanup: None,
                        validation: Vec::new(),
                        commit: None,
                        restart_pid: None,
                        detail: String::new(),
                        target_branch: None,
                        preexisting_failures: Vec::new(),
                        repair_rounds: 0,
                        next_action: None,
                        started_at: Some(chrono::Utc::now().to_rfc3339()),
                        phase_started_at: Some(chrono::Utc::now().to_rfc3339()),
                        activity: Some("Incident detected; preparing intervention".into()),
                        restart_only: false,
                        repair_evidence: None,
                    };
                    let fingerprint = policy::recovery_fingerprint(&paths, &report.incident)?;
                    let restart_allowed = ledger.restarts.get(&fingerprint).copied().unwrap_or(0)
                        < policy::MAX_RESTARTS_PER_FINGERPRINT;
                    write_report(&paths, &config, &dir, &report)?;
                    let intervention_error = match intervene(
                        report::Progress {
                            paths: &paths,
                            config: &config,
                            dir: &dir,
                            policy,
                        },
                        &canonical,
                        &mut report,
                        &_lock,
                        restart_allowed,
                    )
                    .await
                    {
                        Ok(()) => {
                            if !matches!(
                                report.status.as_str(),
                                "waiting_condition" | tool_pool::WAITING_TOOL
                            ) && !candidate::pending(&report.status)
                            {
                                ledger.completed.push(report.incident.id.clone());
                            }
                            if report.restart_only {
                                *ledger.restarts.entry(fingerprint.clone()).or_default() += 1;
                            }
                            None
                        }
                        Err(error) => match report
                            .tool
                            .clone()
                            .map(|tool| {
                                tool_pool::absorb_quota_failure(
                                    &paths,
                                    &canonical,
                                    &config,
                                    &tool,
                                    report.model.as_deref().unwrap_or_default(),
                                    &dir,
                                )
                            })
                            .transpose()?
                            .flatten()
                        {
                            // The supervisor's own tool ran out: wait, never escalate.
                            Some(wait) => {
                                report.status = tool_pool::WAITING_TOOL.into();
                                report.detail = format!("{wait} ({error})");
                                None
                            }
                            None => {
                                report.status = "escalated".into();
                                report.detail = error.to_string();
                                Some(error)
                            }
                        },
                    };
                    let pending = ledger.incidents.get_mut(&report.incident.id).unwrap();
                    policy::settle(
                        pending,
                        &report,
                        intervention_error.as_ref(),
                        chrono::Utc::now().timestamp(),
                        config.watchdog_interval_seconds,
                    );
                    if let Ok(raw) = std::fs::read_to_string(dir.join("tool-error.json")) {
                        if let Ok(error) = serde_json::from_str::<
                            macc_core::coordinator::error_normalizer::ToolError,
                        >(&raw)
                        {
                            if let Some(delay) = error.retry_after_seconds {
                                pending.next_check = Some(
                                    chrono::Utc::now().timestamp().saturating_add(delay as i64),
                                );
                            }
                        }
                    }
                    if policy::pending_exhausted(
                        pending,
                        &report.status,
                        config.max_restart_attempts,
                    ) {
                        // Only changed evidence (or an explicit retry) wakes it again.
                        pending.next_check = None;
                    }
                    if report.status == tool_pool::WAITING_TOOL {
                        // Waiting for a tool is not a failed attempt.
                        pending.status = tool_pool::WAITING_TOOL.into();
                        pending.attempts = pending.attempts.saturating_sub(1);
                        pending.next_check = tool_pool::recorded_wait(&dir).map(|t| t as i64);
                    }
                    if report.status == "recovered" && !report.preexisting_failures.is_empty() {
                        report.detail.push_str(&format!(
                            "; already failing on the unmodified base (not a gate): {}",
                            report.preexisting_failures.join(", ")
                        ));
                    }
                    ledger.last_status = report.status.clone();
                    if let Some(worktree) = report.worktree.as_ref().filter(|path| path.exists()) {
                        let close = !report
                            .diagnosis
                            .as_ref()
                            .is_some_and(|d| d.owner_wait.is_some())
                            && !candidate::pending(&report.status)
                            && (pending.status != "retrying"
                                || pending.attempts >= config.max_restart_attempts);
                        report.worktree_cleanup = Some(
                            workspace::finish(
                                &paths.root,
                                &report.incident.id,
                                worktree,
                                &dir,
                                close,
                                config.retain_repair_branches,
                            )
                            .unwrap_or_else(|e| {
                                macc_core::supervisor::cleanup::Cleanup::Failed {
                                    error: e.to_string(),
                                }
                            }),
                        );
                    }
                    report.phase_started_at = Some(chrono::Utc::now().to_rfc3339());
                    report.activity = None;
                    // After cleanup, so the action never points at a removed slot.
                    report.next_action =
                        policy::next_action(pending, &report, config.max_restart_attempts);
                    write_report(&paths, &config, &dir, &report)?;
                    write_json(
                        &ledger_path,
                        &serde_json::to_value(&ledger)
                            .map_err(|e| MaccError::Validation(e.to_string()))?,
                    )?;
                }
            }
        }
        if response_processed {
            tokio::task::yield_now().await;
        } else {
            tokio::time::sleep(Duration::from_secs(config.watchdog_interval_seconds.max(1))).await;
        }
    }
}
fn io(path: &Path, source: std::io::Error) -> MaccError {
    MaccError::Io {
        path: path.display().to_string(),
        action: "supervisor intervention persistence".into(),
        source,
    }
}
