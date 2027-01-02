use super::repair;
use super::report::{write_json, Intervention};
use super::task_requeue::requeue;
use super::{candidate::Candidate, io};
use macc_core::config::CanonicalConfig;
use macc_core::supervisor::incident;
use macc_core::{MaccError, ProjectPaths, Result};
use serde_json::json;
use std::time::Duration;
pub(super) async fn intervene(
    progress: super::report::Progress<'_>,
    canonical: &CanonicalConfig,
    report: &mut Intervention,
    lock: &macc_core::fs_lock::AdvisoryLock,
    restart_allowed: bool,
) -> Result<()> {
    let (paths, config, dir) = (progress.paths, progress.config, progress.dir);
    let current = super::candidate::inspect(paths, canonical.automation.coordinator.as_ref())?
        .ok_or_else(|| {
            MaccError::Validation("Coordinator incident changed before intervention".into())
        })?;
    if current.id != report.incident.id {
        return Err(MaccError::Validation(
            "Coordinator epoch changed before intervention".into(),
        ));
    }
    progress.policy.ensure_not_stopped(paths)?;
    if report
        .incident
        .reason
        .contains(macc_core::prd_queue::transition::CODE)
    {
        return Err(MaccError::Validation(format!(
            "{}: review and explicitly accept the PRD queue transition; no application repair or AI diagnosis is appropriate", macc_core::prd_queue::transition::CODE
        )));
    }
    config.validate()?;
    // Recheck under the intervention lock before acting on the watchdog preview.
    if let Some(wait) = super::policy::resource_wait(paths, &current, canonical)? {
        let released = !wait.released_tasks.is_empty();
        report.detail = format!(
            "{} · prior reservations: {} · {}",
            macc_core::prd_queue::reporting::RESOURCE_WAIT,
            wait.owners.join(", "),
            if released {
                format!("resources available for {}", wait.released_tasks.join(", "))
            } else {
                "waiting for release".into()
            }
        );
        report.diagnosis = Some(repair::Diagnosis {
            summary: report.detail.clone(),
            task_ids: wait.released_tasks,
            restart_only: released,
            ..Default::default()
        });
        if !released {
            report.status = "waiting_condition".into();
        } else if config.auto_restart && restart_allowed {
            report.restart_only = true;
            restart(paths, canonical, report, lock, &progress, None).await?;
        } else {
            report.status = "ready_to_resume".into();
        }
        return Ok(());
    }
    if super::scoped_prd_recovery::handle(paths, canonical, config, report, &progress)? {
        if config.auto_restart && restart_allowed {
            report.restart_only = true;
            restart(paths, canonical, report, lock, &progress, None).await?;
        } else {
            report.status = "ready_to_resume".into();
            if config.auto_restart {
                report
                    .detail
                    .push_str(" The automatic restart budget is exhausted.");
            }
        }
        return Ok(());
    }
    stop_orphan_jobs(&report.incident).await?;
    macc_core::session_store::checkpoints::recovery::maintain(&paths.root)?;
    if let Some(diagnosis) = super::compliance_review::diagnosis(&paths.root, &report.incident)? {
        write_json(
            &dir.join("review-compliance-block.json"),
            &json!({"diagnosis":diagnosis,"source_repair_attempted":false,"compliance_accepted":false}),
        )?;
        let detail = diagnosis.summary.clone();
        report.diagnosis = Some(diagnosis);
        return Err(MaccError::Validation(detail));
    }
    // A previous decision or a legacy passive delivery wait cannot authorize
    // reuse of the previous repair scope after an operator response or upgrade.
    if report
        .diagnosis
        .as_ref()
        .is_some_and(|d| super::owner_wait::refresh(d, &report.incident))
    {
        report.diagnosis = None;
    }
    let candidate = match Candidate::for_incident(&paths.root, &report.incident)? {
        Some(saved) => {
            let target =
                super::workspace::target(&paths.root, canonical.automation.coordinator.as_ref())?;
            if !saved.can_replay(&paths.root, &target, config)? {
                return deliver(paths, canonical, report, &progress, lock, saved).await;
            }
            report.diagnosis = Some(saved.diagnosis.clone());
            Some(saved)
        }
        None => None,
    };
    let owners = super::owner_wait::pending_roots(&paths.root, &report.incident)?;
    let mut deferred = super::scope::separate(&mut report.incident, owners);
    let publication = super::owner_wait::resume_after_publication(&paths.root, &report.incident)?;
    let published = publication
        .as_ref()
        .map_or(&[][..], |d| d.task_ids.as_slice());
    let restarts = super::scope::defer_restarts(&paths.root, &mut report.incident, published);
    let restart_now = restarts.is_empty();
    deferred.extend(restarts);
    if !deferred.is_empty() {
        write_json(
            &dir.join("deferred-roots.json"),
            &json!({"waiting":deferred,"active":report.incident.tasks.iter().map(|t|&t.id).collect::<Vec<_>>()}),
        )?;
        if report.diagnosis.as_ref().is_some_and(|d| {
            d.task_ids.iter().any(|id| deferred.contains(id)) || d.task_ids.is_empty()
        }) {
            report.diagnosis = None;
        }
    }
    if let Some(diagnosis) = publication.filter(|_| restart_now) {
        report.detail = diagnosis.summary.clone();
        report.diagnosis = Some(diagnosis);
        // Keep the original failure and claim until native sync verifies the
        // checkpoint. A generic unblock would erase the invocation binding.
        if config.auto_restart && restart_allowed {
            report.restart_only = true;
            restart(paths, canonical, report, lock, &progress, None).await?;
        } else {
            report.status = "ready_to_resume".into();
        }
        return Ok(());
    }
    let limit = canonical
        .automation
        .coordinator
        .as_ref()
        .and_then(|cfg| cfg.max_review_cycles);
    let fixes: Vec<_> = report
        .incident
        .tasks
        .iter()
        .filter(|t| {
            t.state == "changes_requested"
                && macc_core::coordinator::review_budget::ensure_resume_available(t, limit).is_ok()
                && !super::scope::waiting(t)
                && incident::repair_candidate(t)
        })
        .map(|t| t.id.clone())
        .collect();
    if !fixes.is_empty() && restart_allowed && config.auto_restart && config.repair_enabled {
        report.detail = format!(
            "Resuming requested corrections without dispatching another review: {}",
            fixes.join(", ")
        );
        return restart_only(paths, canonical, report, lock, &progress, &fixes).await;
    }
    if !report.incident.tasks.is_empty()
        && report
            .incident
            .tasks
            .iter()
            .all(|t| t.task_runtime.last_error_origin.as_deref() == Some("review_budget"))
    {
        let mut reasons = vec![];
        let mut available = vec![];
        for task in &report.incident.tasks {
            match macc_core::coordinator::review_budget::ensure_resume_available(task, limit) {
                Ok(()) => available.push(task.id.clone()),
                Err(reason) => reasons.push(format!("{}: {reason}", task.id)),
            }
        }
        if !available.is_empty() && restart_allowed && config.auto_restart {
            return restart_only(paths, canonical, report, lock, &progress, &available).await;
        }
        if available.is_empty() {
            return Err(MaccError::Validation(reasons.join("\n")));
        }
    }
    let publications = macc_core::coordinator::decisions::recover_target_publications(&paths.root)?;
    let mut candidates = report
        .incident
        .tasks
        .iter()
        .filter(|task| incident::repair_candidate(task))
        .peekable();
    if candidates.peek().is_some() && candidates.all(|task| publications.contains_key(&task.id)) {
        report.status = "waiting_condition".into();
        report.detail = publications
            .into_iter()
            .map(|(task, message)| format!("{task}: {message}"))
            .collect::<Vec<_>>()
            .join("\n");
        return Ok(());
    }
    if let Some(diagnosis) = super::resume_checks::recorded_wait(
        &paths.root,
        canonical.automation.coordinator.as_ref(),
        &report.incident,
    ) {
        report.status = "waiting_condition".into();
        report.detail = diagnosis.summary.clone();
        report.diagnosis = Some(diagnosis);
        return Ok(());
    }
    if let Some(diagnosis) =
        super::external_verification::pending_diagnosis(&paths.root, &report.incident)?
    {
        if diagnosis.owner_wait.is_some() {
            report.status = "waiting_condition".into();
            report.detail = diagnosis.summary.clone();
            report.diagnosis = Some(diagnosis);
            return Ok(());
        }
        let detail = format!(
            "{} {}",
            diagnosis.summary,
            diagnosis.external_prerequisites.join("; ")
        );
        report.diagnosis = Some(diagnosis);
        return Err(MaccError::Validation(detail));
    }
    if let Some(diagnosis) = super::external_verification::diagnosis(&report.incident) {
        report.detail = diagnosis.summary.clone();
        report.diagnosis = Some(diagnosis);
        return Err(MaccError::Validation("DM_EXTERNAL_VERIFICATION: diagnostic report retained; provide and independently verify the selected assistance, or explicitly reconcile the decision. Source edits and an unchanged restart cannot satisfy it.".into()));
    }
    // The engine stopped while every incident task was between phases: no
    // task failed and nothing needs repairing — the restarted run resumes
    // their pending test, review, fix or merge. No AI call is needed.
    if incident::resumable_by_restart(&report.incident) {
        if !config.auto_restart {
            return Err(MaccError::Validation("Automatic restart is disabled; coordinator phases are intact and can be resumed manually".into()));
        }
        if restart_allowed {
            let ids: Vec<String> = report.incident.tasks.iter().map(|t| t.id.clone()).collect();
            report.detail = format!(
                "The coordinator stopped ({}) while {} {} between phases; no task failed, so it was restarted to resume {}.",
                report.incident.reason,
                describe_tasks(&report.incident),
                if ids.len() == 1 { "was" } else { "were" },
                if ids.len() == 1 { "it" } else { "them" },
            );
            return restart_only(paths, canonical, report, lock, &progress, &ids).await;
        }
        report.detail = format!(
            "The coordinator already stopped the same way after a supervisor restart ({}); diagnosing instead of restarting again.",
            report.incident.reason
        );
    }
    if config.repair_enabled && config.auto_restart && restart_allowed {
        if let Some(ids) = super::output_protocol_recovery::recover(paths, &report.incident, dir)? {
            report.detail="MACC output protocol recovery after runtime update/explicit retry; retained work must pass native validation and delivery".into();
            return restart_only(paths, canonical, report, lock, &progress, &ids).await;
        }
    }
    if config.repair_enabled && config.auto_restart && restart_allowed {
        if let Some(ids) = super::review_protocol_recovery::recover(paths, &report.incident, dir)? {
            report.detail="MACC-REVIEW-PROTOCOL-REFRESH: restarting the retained review after runtime update or explicit retry; no acceptance inferred".into();
            return restart_only(paths, canonical, report, lock, &progress, &ids).await;
        }
    }
    if config.repair_enabled && config.auto_restart && restart_allowed {
        if let Some(ids) = super::decision_budget_recovery::recover(paths, &report.incident, dir)? {
            report.detail=format!("{}: current prompts fit the configured policy; resuming {} without a source repair or budget override",macc_core::coordinator::decisions::CONTEXT_BUDGET_CODE,ids.join(", "));
            return restart_only(paths, canonical, report, lock, &progress, &ids).await;
        }
    }
    if config.repair_enabled && config.auto_restart {
        let checkpoint_recovery = if restart_allowed {
            super::checkpoint_recovery::recover(paths, &report.incident, dir)
        } else {
            super::checkpoint_recovery::preview(paths, &report.incident, dir)
        };
        if let Err(error) = &checkpoint_recovery {
            report.diagnosis = Some(repair::Diagnosis {owner_wait: None, resume_check_ids:Default::default(),
                summary: format!("MACC-CHECKPOINT-CONTEXT-DRIFT: retained checkpoint recovery was refused: {error}"),
                repairable: false, requires_human: true, restart_only: false,
                task_ids: report.incident.tasks.iter().filter(|t| incident::repair_candidate(t)).map(|t|t.id.clone()).collect(),
                external_prerequisites: vec![],
                retry_at: None, unavailable_tool: None, related_task_ids: vec![],
                macc_findings: vec!["Checkpoint recovery stopped before application repair; inspect checkpoint-recovery-blocked.json for the exact changed field. Worktree content drift may indicate a tool still writing after invocation shutdown; it does not establish an ownership conflict.".into()],
                macc_repair_required: false,
            });
        }
        if let Some(ids) = checkpoint_recovery? {
            if !restart_allowed {
                let message = format!("{}: native checkpoint recovery validated, but the restart budget for this unchanged work and decision binding is exhausted. Evidence: checkpoint-recovery.json. No checkpoint was reconciled and retained work is preserved; inspect the recurring refresh before explicitly retrying.", super::checkpoint_recovery::RESTART_LIMIT);
                report.diagnosis = Some(repair::Diagnosis {
                    owner_wait: None,
                    resume_check_ids: Default::default(),
                    summary: message.clone(),
                    repairable: false,
                    requires_human: false,
                    restart_only: false,
                    task_ids: ids,
                    external_prerequisites: vec![],
                    retry_at: None,
                    unavailable_tool: None,
                    related_task_ids: vec![],
                    macc_findings: vec![
                        "Native context refresh recurred with unchanged semantic recovery evidence"
                            .into(),
                    ],
                    macc_repair_required: true,
                });
                return Err(MaccError::Validation(message));
            }
            report.detail = format!("MACC-CHECKPOINT-CONTEXT-DRIFT: execution context recovered without changing task requirements for {}",ids.join(", "));
            return restart_only(paths, canonical, report, lock, &progress, &ids).await;
        }
    }
    // The supervisor commits the repair itself: fail before spending AI calls.
    let identity = macc_core::git::missing_git_identity_fields(&paths.root);
    if config.repair_enabled && !identity.is_empty() {
        return Err(MaccError::Validation(format!(
            "Git identity is missing ({}); the supervisor cannot commit a repair",
            identity.join(", ")
        )));
    }
    // A tool in a usage-limit cooldown falls back to the next enabled tool.
    // With none available the intervention waits instead of escalating.
    let agent = match super::tool_pool::select(paths, canonical, config)? {
        super::tool_pool::Selection::Available(agent) => *agent,
        selection @ super::tool_pool::Selection::Unavailable { until, .. } => {
            report.status = super::tool_pool::WAITING_TOOL.into();
            report.detail = selection.message().unwrap_or_default();
            super::tool_pool::record_wait(dir, until)?;
            return Ok(());
        }
    };
    report.tool = Some(agent.id.clone());
    report.model = (!agent.model.is_empty()).then(|| agent.model.clone());
    report.effort = (!agent.effort.is_empty()).then(|| agent.effort.clone());
    let target = super::workspace::target(&paths.root, canonical.automation.coordinator.as_ref())?;
    report.target_branch = target.branch.clone();
    use super::workspace::advance::{Change, Resolver};
    let mut resolver = Resolver::new(&agent, &progress, 0);
    if let Some(r) = &mut resolver {
        r.replay_context = Some((&paths.root, report));
    }
    if let Some(saved) = candidate.as_ref() {
        if !saved.can_replay(&paths.root, &target, config)? {
            return Err(MaccError::Validation(
                "Reconciliation deferred: candidate or reference changed".into(),
            ));
        }
    }
    super::workspace::reconcile_pending(paths, config).await?;
    if let Some(change) = super::workspace::advance::replay(
        &paths.root,
        &report.incident.id,
        &target,
        dir,
        resolver.as_ref().map(|r| r as _),
    )
    .await?
    {
        if let Some(saved) = candidate.as_ref() {
            saved.archive_for_revalidation(&paths.root, dir)?;
        }
        if change != Change::Administrative {
            report.diagnosis = None;
        }
        progress.step(
            report,
            format!(
                "Retained repair reconciled ({change:?}). Revalidating on {}",
                target.base
            ),
        )?;
    } else if candidate.is_some() {
        return Err(MaccError::Validation(
            "Reconciliation deferred: retained candidate slot was not available".into(),
        ));
    }
    let worktree =
        super::workspace::prepare_async(paths, config, &report.incident.id, &target).await?;
    report.worktree = Some(worktree.clone());
    agent.prepare_settings(&worktree)?;
    // A previous reference-only attempt may have left unrelated changes in
    // the supervisor slot. Never mix them into this worker's correction.
    let mut correction = None;
    if candidate.is_none() {
        if let [task] = report.incident.tasks.as_slice() {
            if super::worker_patch::correction(task)
                && macc_core::coordinator::decisions::pending_for_task(&paths.root, &task.id)?
                    .is_none()
            {
                correction = Some(
                    super::worker_patch::Preview::isolate(&paths.root, task, &target.base, &agent)
                        .await?,
                );
                report.diagnosis = None;
            }
        }
    }
    let capture_bindings = |incident: &incident::Incident| {
        macc_core::coordinator::resume_check::DiagnosisSnapshot::capture(
            &paths.root,
            canonical.automation.coordinator.as_ref(),
            &incident.tasks,
        )
    };
    let mut bindings = correction
        .as_ref()
        .map(|_| capture_bindings(&report.incident));
    let activity = if report.diagnosis.is_some() {
        "Reusing the recorded diagnosis".to_string()
    } else {
        format!(
            "AI diagnosis with {} (logs, task requirements, source)",
            agent.id
        )
    };
    progress.enter(report, "diagnosing", activity)?;
    let mut diagnosis = if let Some(cached) = report.diagnosis.clone() {
        cached
    } else {
        let result = repair::diagnose(
            &agent,
            &paths.root,
            correction.as_ref().map_or(worktree.as_path(), |p| p.path()),
            dir,
            &report.incident,
            canonical.automation.coordinator.as_ref(),
            &mut report.diagnosis,
        )
        .await;
        if let Err(error) = &result {
            // A malformed proposal is not the absence of a diagnosis. Keep the
            // exact response/parsed report, but never reuse it as repair authority.
            if let Some(retained) = &mut report.diagnosis {
                retained.requires_human = true;
                retained.repairable = false;
                retained.restart_only = false;
                retained.resume_check_ids.clear();
            }
            write_json(
                &dir.join("diagnosis-error.json"),
                &json!({"error":error.to_string()}),
            )?;
            report.detail = error.to_string();
            progress.step(report, "Diagnosis retained; recovery proposal rejected")?;
        }
        result?
    };
    progress.policy.ensure_not_stopped(paths)?;
    if let Some(input) = &correction {
        input.check_tree()?;
    }
    for id in deferred {
        if !diagnosis.related_task_ids.contains(&id) {
            diagnosis.related_task_ids.push(id)
        }
    }
    super::policy::enrich(
        &mut diagnosis,
        &report.incident,
        chrono::Utc::now().timestamp(),
    );
    report.detail = diagnosis.summary.clone();
    report.diagnosis = Some(diagnosis.clone());
    super::product_findings::publish(paths, report, &diagnosis)?;
    if !diagnosis.macc_repair_required && diagnosis.waiting_for_checks() {
        report.status = "waiting_condition".into();
        return Ok(());
    }
    super::product_findings::ensure_application_repair(&diagnosis)?;
    if diagnosis.owner_wait.is_some() {
        return super::owner_wait::handle(&agent, &progress, &worktree, &diagnosis, report).await;
    }
    if diagnosis.restart_only && !diagnosis.requires_human {
        if !config.auto_restart {
            return Err(MaccError::Validation(
                "Automatic restart is disabled; start the coordinator manually when ready".into(),
            ));
        }
        if !restart_allowed {
            return Err(MaccError::Validation(format!(
                "The coordinator already stopped the same way after a supervisor restart; not restarting again: {}",
                diagnosis.summary
            )));
        }
        let ids = if diagnosis.task_ids.is_empty() {
            report.incident.tasks.iter().map(|t| t.id.clone()).collect()
        } else {
            diagnosis.task_ids.clone()
        };
        return restart_only(paths, canonical, report, lock, &progress, &ids).await;
    }
    if !diagnosis.requires_human
        && !diagnosis.repairable
        && config.repair_enabled
        && config.auto_restart
        && restart_allowed
    {
        if let Some(ids) =
            super::checkpoint_recovery::after_diagnosis(paths, &report.incident, dir)?
        {
            report.detail="Native checkpoint decision context reconciled; resuming retained phases without source repair".into();
            return restart_only(paths, canonical, report, lock, &progress, &ids).await;
        }
    }
    // An older agent may request product input without an owner packet even
    // after the protocol retry. Never reinterpret an external or technical wait.
    if diagnosis.requires_human
        && diagnosis.external_prerequisites.is_empty()
        && diagnosis.resume_check_ids.is_empty()
        && diagnosis.unavailable_tool.is_none()
        && diagnosis.retry_at.is_none()
        && report
            .incident
            .tasks
            .iter()
            .any(macc_core::coordinator::phase_diagnostics::retained_fix_obstacle)
    {
        if let Some(binding) = bindings.as_ref() {
            return super::owner_wait::clarify(
                paths,
                canonical.automation.coordinator.as_ref(),
                report,
                &diagnosis,
                binding,
                &diagnosis.summary,
            );
        }
    }
    if diagnosis.requires_human || !diagnosis.repairable {
        return Err(MaccError::Validation(format!(
            "Intervention escalated: {}",
            diagnosis.summary
        )));
    }
    // Parked tasks are never repair roots: an incident made only of them must
    // not reach source repair without a verified root either.
    if diagnosis.task_ids.is_empty()
        && (!report.incident.tasks.is_empty() || !report.incident.parked_tasks.is_empty())
    {
        return Err(MaccError::Validation(
            "Diagnosis did not identify repaired root tasks".into(),
        ));
    }
    if !config.repair_enabled {
        return Err(MaccError::Validation(
            "Automatic repair is disabled; diagnosis retained. Enable repair_enabled to continue"
                .into(),
        ));
    }
    super::worker_patch::select_owner(&mut diagnosis, &report.incident);
    report.diagnosis = Some(diagnosis.clone());
    let source_repair_refs =
        match super::external_verification::source_repair_refs(&paths.root, &diagnosis.task_ids) {
            Ok(refs) => refs,
            Err(error) => {
                diagnosis.requires_human = true;
                diagnosis.repairable = false;
                diagnosis.summary = format!("DM_PENDING: {error}");
                diagnosis.external_prerequisites.push(error.to_string());
                report.diagnosis = Some(diagnosis);
                return Err(error);
            }
        };
    if !source_repair_refs.is_empty() && !config.ai_verification_enabled {
        return Err(MaccError::Validation("Native source prerequisite recovery requires independent AI verification; no external decision will be cleared by tests alone".into()));
    }
    report.validation = repair::validation_commands(&paths.root, config)?;
    let scope = super::candidate::Scope::capture(&paths.root, &diagnosis.task_ids)?;
    let revalidate = candidate
        .as_ref()
        .is_some_and(|c| c.diagnosis.task_ids == diagnosis.task_ids && c.worktree == worktree);
    if let [id] = diagnosis.task_ids.as_slice() {
        if let Some(task) = report
            .incident
            .tasks
            .iter()
            .find(|t| t.id == *id && super::worker_patch::correction(t))
        {
            if !source_repair_refs.is_empty() || revalidate {
                return Err(MaccError::Validation(
                    "A retained correction cannot replace a governed source publication".into(),
                ));
            }
            if correction.is_none() {
                bindings = Some(capture_bindings(&report.incident));
                correction = Some(
                    super::worker_patch::Preview::isolate(&paths.root, task, &target.base, &agent)
                        .await?,
                );
            }
        }
    }
    let verified = match repair::fix(
        &agent, &progress, &worktree, &diagnosis, report, revalidate, correction,
    )
    .await?
    {
        repair::Outcome::Verified(verified) => verified,
        repair::Outcome::Clarify(question) => {
            progress.policy.ensure_not_stopped(paths)?;
            let Some(bindings) = bindings else {
                return Err(MaccError::Validation(format!(
                    "{}: {question}",
                    repair::HUMAN_DECISION
                )));
            };
            return super::owner_wait::clarify(
                paths,
                canonical.automation.coordinator.as_ref(),
                report,
                &diagnosis,
                &bindings,
                &question,
            );
        }
    };
    let proof = verified.proof;
    if let Some(patch) = verified.patch {
        progress.policy.ensure_not_stopped(paths)?;
        if !source_repair_refs.is_empty()
            || verified.authority != repair::contract::authority(&paths.root, report, &diagnosis)?
            || scope != super::candidate::Scope::capture(&paths.root, &diagnosis.task_ids)?
        {
            return Err(MaccError::Validation(
                "Worker patch scope changed or requires source publication".into(),
            ));
        }
        let task = report
            .incident
            .tasks
            .iter()
            .find(|t| t.id == diagnosis.task_ids[0])
            .expect("worker patch owner");
        let id = task.id.clone();
        write_json(
            &dir.join("worker-patch.json"),
            &json!({"task":id,"backup":patch.backup(),"integrated_tree":patch.tree(),"proof":proof,"feature_accepted":false}),
        )?;
        macc_core::service::coordinator_workflow::resume_worker_patch(
            paths,
            canonical.automation.coordinator.as_ref(),
            task,
            &patch,
        )?;
        report.detail=format!("Validated correction returned to {id} as unfinished work. Resume {} on the retained worker. Acceptance remains open.",task.current_phase());
        report.status = "ready_to_resume".into();
        if config.auto_restart && restart_allowed {
            restart(paths, canonical, report, lock, &progress, None).await?;
        }
        return Ok(());
    }
    let proof = format!(
        "{proof}; tests={}; AI verification={}",
        if config.tests_enabled {
            "enabled"
        } else {
            "skipped by configuration"
        },
        if config.ai_verification_enabled {
            "enabled"
        } else {
            "skipped by configuration"
        }
    );
    let candidate = Candidate::retain(
        &paths.root,
        &target,
        report,
        proof,
        source_repair_refs,
        scope,
        config,
    )?;
    deliver(paths, canonical, report, &progress, lock, candidate).await
}

async fn deliver(
    paths: &ProjectPaths,
    canonical: &CanonicalConfig,
    report: &mut Intervention,
    progress: &super::report::Progress<'_>,
    lock: &macc_core::fs_lock::AdvisoryLock,
    mut candidate: Candidate,
) -> Result<()> {
    let config = progress.config;
    report.repair_rounds = candidate.rounds;
    report.validation = candidate.validation.clone();
    report.preexisting_failures = candidate.preexisting.clone();
    report.diagnosis = Some(candidate.diagnosis.clone());
    report.commit = Some(candidate.commit.clone());
    report.worktree = candidate
        .owns_worktree()
        .then(|| candidate.worktree.clone());
    report.target_branch = candidate.branch.clone();
    report.repair_evidence = Some(candidate.source.clone());
    report.detail = candidate.proof.clone();
    progress.policy.ensure_not_stopped(paths)?;
    if let Err(e) = candidate.check(&paths.root, config) {
        report.status = "integration_deferred".into();
        report.detail = e.to_string();
        return Ok(());
    }
    progress.enter(
        report,
        "integrating",
        "Checking publication authority for the verified candidate",
    )?;
    let authorization = if candidate.was_published() {
        None
    } else {
        Some(match candidate.authorize(&paths.root) {
            Ok(super::candidate::Authority::Granted(authority, guard)) => (authority, guard),
            Ok(super::candidate::Authority::Waiting(reason)) => {
                report.status = "awaiting_approval".into();
                report.detail = reason;
                return Ok(());
            }
            Err(e) => {
                report.status = "integration_deferred".into();
                report.detail = e.to_string();
                return Ok(());
            }
        })
    };
    if let Some((authority, _)) = &authorization {
        write_json(&progress.dir.join("publication-authority.json"), authority)?;
    }
    let target = super::workspace::target(&paths.root, canonical.automation.coordinator.as_ref())?;
    progress.policy.ensure_not_stopped(paths)?;
    if let Err(e) = candidate.publish(&paths.root, &target) {
        report.status = "integration_deferred".into();
        report.detail = e.to_string();
        return Ok(());
    }
    if let Some((authority, _guard)) = authorization {
        candidate.record_publication(&paths.root, authority)?;
    }
    progress.enter(
        report,
        "requeuing",
        "Checking verified files and reconciling retained workers",
    )?;
    progress.policy.ensure_not_stopped(paths)?;
    let handoff = async {
        if !candidate.decisions.is_empty() {
            macc_core::coordinator::decisions::Store::open(&paths.root)?.complete_source_repairs(
                &candidate.decisions,
                &candidate.base,
                &candidate.commit,
                &candidate.proof,
            )?;
        }
        super::task_requeue::resume_published(paths, canonical, &candidate, progress, report).await
    }
    .await;
    if let Err(e) = handoff {
        report.status = "resume_pending".into();
        report.detail = e.to_string();
        return Ok(());
    }
    if !config.auto_restart {
        report.status = "repair_integrated".into();
        report.next_action = Some("Repair integrated and retained work reconciled. Automatic restart is disabled; start `macc coordinator run` when ready.".into());
        report.detail = format!("{}; repair integrated and tasks requeued; automatic restart disabled, coordinator remains stopped", report.detail);
        progress.step(
            report,
            "Repair integrated; start the coordinator manually when ready",
        )?;
        return Ok(());
    }
    if let Err(e) = restart(paths, canonical, report, lock, progress, None).await {
        progress.policy.ensure_not_stopped(paths)?;
        report.status = "resume_pending".into();
        report.detail = e.to_string();
    }
    Ok(())
}

/// Recovery without a source repair: requeue the incident's roots (tasks
/// between phases keep their state) and restart the coordinator.
async fn restart_only(
    paths: &ProjectPaths,
    canonical: &CanonicalConfig,
    report: &mut Intervention,
    lock: &macc_core::fs_lock::AdvisoryLock,
    progress: &super::report::Progress<'_>,
    ids: &[String],
) -> Result<()> {
    report.restart_only = true;
    progress.enter(
        report,
        "requeuing",
        format!("Resuming {} without a source repair", ids.join(", ")),
    )?;
    progress.policy.ensure_not_stopped(paths)?;
    let proof = format!("supervisor restart: incident {}", report.incident.id);
    requeue(paths, canonical, ids, &proof, true)?;
    restart(paths, canonical, report, lock, progress, Some(ids)).await
}

fn describe_tasks(incident: &incident::Incident) -> String {
    incident
        .tasks
        .iter()
        .map(|t| format!("{} ({})", t.id, t.state))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Restart the managed coordinator and wait until it is ready.
async fn restart(
    paths: &ProjectPaths,
    canonical: &CanonicalConfig,
    report: &mut Intervention,
    lock: &macc_core::fs_lock::AdvisoryLock,
    progress: &super::report::Progress<'_>,
    requeued: Option<&[String]>,
) -> Result<()> {
    progress.enter(
        report,
        "restart_requested",
        "Restarting the coordinator; recovery not yet verified",
    )?;
    progress.policy.ensure_not_stopped(paths)?;
    // A restart-only operation can requeue a strict subset of the incident.
    // Other blocked roots must not make its observation fail.
    let ids = requeued.map(<[String]>::to_vec).unwrap_or_else(|| {
        report
            .diagnosis
            .as_ref()
            .map(|d| d.task_ids.clone())
            .filter(|ids| !ids.is_empty())
            .unwrap_or_else(|| report.incident.tasks.iter().map(|t| t.id.clone()).collect())
    });
    // A native resume validates the retained tree during startup before
    // publishing the new claim. Use the watchdog window for that scan.
    let native = report.restart_only
        && (macc_core::prd_queue::reporting::is_resource_wait(&report.incident.reason)
            || report.incident.tasks.iter().any(|t| {
                ids.contains(&t.id)
                    && (t.task_runtime.last_error_code.as_deref() == Some("E902")
                        || macc_core::coordinator::phase_diagnostics::retained_fix_obstacle(t))
                    && t.task_runtime.extra.contains_key("decision_context")
            }));
    let wait_seconds = if native {
        progress.config.log_analysis_window_seconds.max(30)
    } else {
        30
    };
    let launch = macc_core::service::coordinator::launch_after_intervention(
        paths,
        canonical.automation.coordinator.as_ref(),
        lock,
    )?;
    let pid = launch.group.leader;
    report.restart_pid = Some(pid);
    let old_run = report.incident.run_id.clone();
    super::restart_observation::wait(
        paths,
        progress.policy,
        &old_run,
        &launch,
        &ids,
        Duration::from_secs(wait_seconds),
        || {
            write_json(
                &paths.root.join(".macc/state/coordinator-supervisor.json"),
                &json!({"coordinator_pid":pid,"supervisor_pid":std::process::id()}),
            )?;
            std::fs::write(
                paths.root.join(".macc/state/coordinator.pid"),
                format!("{pid}\n"),
            )
            .map_err(|e| io(&paths.root, e))?;
            progress.step(
                report,
                "Coordinator ready; checking that repaired tasks resume",
            )
        },
    )
    .await?;
    report.status = "recovered".into();
    Ok(())
}
/// A crashed engine can leave performers alive. Signal only their recorded groups.
async fn stop_orphan_jobs(incident: &macc_core::supervisor::incident::Incident) -> Result<()> {
    for task in incident.tasks.iter().filter(|task| task.state != "todo") {
        let runtime = &task.task_runtime;
        if let Some(pid) = runtime.pid.or_else(|| {
            runtime
                .performer_group
                .as_ref()
                .map(|g| i64::from(g.leader))
        }) {
            let task = task.clone();
            tokio::task::spawn_blocking(move || {
                macc_core::service::coordinator_workflow::stop_task_process(&task, pid)
            })
            .await
            .map_err(|error| {
                MaccError::Validation(format!("Stopping orphan performer: {error}"))
            })??;
        }
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use macc_core::process_ownership::launched_group::{LaunchedGroup, Scope};
    use std::{os::unix::process::CommandExt, process::Command};

    #[tokio::test]
    async fn orphan_recovery_uses_the_registered_group_even_after_the_pid_was_cleared() {
        let mut child = Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let group = LaunchedGroup::from_child(
            pid,
            "ff2edfb5-cb3c-4878-815e-a87eddc84513".parse().unwrap(),
            Scope::PerformerGroup,
        );
        let incident = incident::Incident {
            id: "incident".into(),
            run_id: "run".into(),
            epoch: 1,
            reason: "coordinator exited".into(),
            run_status: Some("crashed".into()),
            parked_tasks: vec![],
            recent_events: vec![],
            tasks: vec![serde_json::from_value(json!({
                "id":"T","state":"claimed","task_runtime":{"performer_group":group}
            }))
            .unwrap()],
        };
        let result = stop_orphan_jobs(&incident).await;
        // Reap this fixture even if the regression returns without signalling it.
        let stopped = child.try_wait().unwrap().is_some();
        if !stopped {
            let _ = child.kill();
        }
        child.wait().unwrap();
        result.unwrap();
        assert!(stopped, "registered performer survived orphan recovery");
    }
}
