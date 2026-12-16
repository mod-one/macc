//! Durable queue wake requests and decision-answer handoff.
use super::*;

const WAKE: &str = ".macc/state/resume-after-decision.json";

#[derive(Serialize, Deserialize, PartialEq)]
pub(super) struct Wake {
    pub(super) entry: Entry,
    pub(super) reference: String,
    pub(super) decisions: BTreeSet<String>,
    #[serde(default)]
    pub(super) operator_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) projection: Option<super::projection::ProjectedWake>,
}

impl Wake {
    pub(super) fn save(&self, paths: &ProjectPaths) -> Result<()> {
        let _lock = super::projection::wake_lock(&paths.root)?;
        self.save_locked(paths)
    }

    pub(super) fn save_locked(&self, paths: &ProjectPaths) -> Result<()> {
        crate::atomic_write(
            paths,
            &paths.root.join(WAKE),
            &serde_json::to_vec(self).map_err(|e| invalid(e.to_string()))?,
        )
    }

    pub(super) fn load(root: &Path) -> Result<Option<Self>> {
        match std::fs::read(root.join(WAKE)) {
            Ok(raw) => serde_json::from_slice(&raw)
                .map(Some)
                .map_err(|e| invalid(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(invalid(e.to_string())),
        }
    }

    pub(super) fn resolved_decisions(&self, root: &Path) -> Result<BTreeSet<String>> {
        let Some(store) = decisions::Store::inspect_registered(root)? else {
            return Ok(BTreeSet::new());
        };
        let mut ready = BTreeSet::new();
        for id in &self.decisions {
            let decision = store.decision(id)?;
            let plan = store.plan(&decision.plan_id)?;
            if plan.source != self.entry.path || plan.reference_branch != self.reference {
                return Ok(BTreeSet::new());
            }
            if matches!(
                decision.status.as_str(),
                "resolved" | "superseded" | "investigating_requested"
            ) || store.project_instruction_reconciled_for_plan(&decision, &plan)?
                || (decision.status == "awaiting_effects" && !continuity::unavailable(&decision))
                || (continuity::unavailable(&decision) && {
                    let paths = ProjectPaths::from_root(root);
                    let canonical = crate::load_canonical_config(&paths.config_path)?;
                    match canonical.automation.coordinator {
                        Some(cfg) => continuity::can_continue(root, &cfg)?,
                        None => false,
                    }
                })
            {
                ready.insert(id.clone());
            }
        }
        Ok(ready)
    }
}

/// Older precondition failures stopped before there was a decision wake ticket.
pub(crate) fn arm_publication_wait(
    paths: &ProjectPaths,
    source: &str,
    reference: &str,
    decisions: BTreeSet<String>,
) -> Result<()> {
    let _queue = super::super::progress_store::lock(&paths.root)?;
    let progress = load(&paths.root)?;
    if !matches!(progress.status.as_str(), "blocked" | "failed" | "paused") {
        return Ok(());
    }
    let Some(entry) = progress
        .entries
        .get(progress.next)
        .filter(|e| e.path == source)
    else {
        return Ok(());
    };
    let _lock = super::projection::wake_lock(&paths.root)?;
    let mut ticket = Wake::load(&paths.root)?.unwrap_or_else(|| Wake {
        entry: entry.clone(),
        reference: reference.into(),
        decisions: Default::default(),
        operator_requested: false,
        projection: None,
    });
    if ticket.entry == *entry
        && ticket.reference == reference
        && !decisions.is_subset(&ticket.decisions)
    {
        ticket.decisions.extend(decisions);
        ticket.save_locked(paths)?;
    }
    Ok(())
}

/// Persist the wake before exiting the run. An answer racing the stop can
/// then be observed by either the answering client or this coordinator.
pub(crate) fn arm_blocked_run(
    paths: &ProjectPaths,
    cfg: &CoordinatorConfig,
    entry: &Entry,
    handled: &mut BTreeSet<String>,
) -> Result<bool> {
    let registry = transition::registry(&paths.root, cfg)?;
    let decisions = registry
        .tasks
        .iter()
        .filter(|t| t.state == "blocked" && entry.task_ids.contains(&t.id))
        .filter_map(crate::coordinator::phase_diagnostics::decision_wait_id)
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    let mut ticket = Wake {
        entry: entry.clone(),
        reference: CoordinatorConfigResolved::resolve(Some(cfg)).reference_branch,
        decisions,
        operator_requested: false,
        projection: None,
    };
    // A parked PRD can receive an answer while the active PRD is waiting on
    // an ordinary external condition. The ticket stays bound to the active
    // entry. Eligibility of other entries is checked against their own plans.
    let parked_waits = crate::prd_queue::has_parked_checks(&paths.root, Some(cfg))?
        || crate::prd_queue::retained_tasks(&paths.root)?
            .iter()
            .any(|task| {
                crate::coordinator::phase_diagnostics::blocked_decision_id(task).is_some()
                    || (task.state == "todo"
                        && task
                            .task_runtime
                            .extra
                            .get("decision_wait_status")
                            .is_some_and(|s| s == "resolved"))
            });
    // Publish before reading decision status so an answer racing this stop is observed.
    if ticket.decisions.is_empty() && !parked_waits {
        cancel_wait(&paths.root)?;
        return Ok(false);
    }
    ticket.save(paths)?;
    let resolved = ticket.resolved_decisions(&paths.root)?;
    let retry = resolved.iter().any(|id| !handled.contains(id));
    handled.extend(resolved.iter().cloned());
    if !resolved.is_empty() {
        ticket.decisions.retain(|id| !resolved.contains(id));
        if ticket.decisions.is_empty() && !parked_waits {
            cancel_wait(&paths.root)?;
        } else {
            ticket.save(paths)?;
        }
    }
    // The parked decision may have changed between the scheduler's last
    // eligibility check and publication of this ticket.
    Ok(retry || (parked_waits && continuity::can_continue(&paths.root, cfg)?))
}

pub(crate) fn cancel_wait(root: &Path) -> Result<()> {
    let _lock = super::projection::wake_lock(root)?;
    let file = root.join(WAKE);
    match std::fs::remove_file(&file) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(invalid(format!("{}: {e}", file.display()))),
    }
}

/// A terminal run may still have a live managed wrapper while it publishes
/// its exit receipt. Allow that wrapper to exit before attempting a new launch.
pub(crate) fn wake_after_answer(root: &Path, id: &str) -> Result<Option<String>> {
    let Some(ticket) = Wake::load(root)? else {
        return Ok(None);
    };
    if !ticket.decisions.contains(id)
        && !crate::prd_queue::retained_tasks(root)?
            .iter()
            .any(|task| crate::coordinator::phase_diagnostics::decision_wait_id(task) == Some(id))
    {
        return Ok(None);
    }
    let paths = ProjectPaths::from_root(root);
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while running(&paths)? && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    wake_after_decision(root)
}

/// Only a wake bound to the current queue entry can restart it. The supervisor
/// also retries this check after a crash between the answer and process launch.
pub fn wake_after_decision(root: &Path) -> Result<Option<String>> {
    let Some(ticket) = eligible_wake(root)? else {
        return Ok(None);
    };
    let paths = ProjectPaths::from_root(root);
    resume_queue(&paths, None, Some(&ticket))
}

pub(super) fn eligible_wake(root: &Path) -> Result<Option<Wake>> {
    let Some(ticket) = Wake::load(root)? else {
        return Ok(None);
    };
    let cfg = crate::load_canonical_config(&ProjectPaths::from_root(root).config_path)?;
    if !ticket.operator_requested && !cfg.automation.supervisor.unwrap_or_default().auto_restart {
        return Ok(None);
    }
    let progress = load(root)?;
    if (!ticket.operator_requested && progress.status == "stopped_by_user")
        || CoordinatorConfigResolved::resolve(cfg.automation.coordinator.as_ref()).reference_branch
            != ticket.reference
    {
        return Ok(None);
    }
    if !progress
        .entries
        .get(progress.next)
        .is_some_and(|e| e == &ticket.entry)
    {
        return Ok(None);
    }
    if running(&ProjectPaths::from_root(root))? {
        return Ok(None);
    }
    decisions::replay_approved_publications(root, &ticket.reference)?;
    if !super::projection::projection_acknowledged(root, &ticket)? {
        return Ok(None);
    }
    if let Ok((_, plan)) = decisions::read_active_plan(root) {
        decisions::check_supervised_resume(root, &plan.id)?;
    }
    if !ticket.operator_requested
        && ticket.resolved_decisions(root)?.is_empty()
        && !cfg
            .automation
            .coordinator
            .as_ref()
            .map(|config| observed_release(root, config))
            .transpose()?
            .unwrap_or(false)
        && !cfg
            .automation
            .coordinator
            .as_ref()
            .map(|cfg| continuity::can_continue(root, cfg))
            .transpose()?
            .unwrap_or(false)
    {
        return Ok(None);
    }
    Ok(Some(ticket))
}

fn observed_release(root: &Path, config: &CoordinatorConfig) -> Result<bool> {
    crate::coordinator::resume_check::wake::ready(
        root,
        config,
        &transition::registry(root, config)?,
    )
}

/// A successful native observation may have no associated decision. Keep
/// operator and projection tickets intact, including their stronger fences.
pub(crate) fn arm_observed_release(root: &Path, config: &CoordinatorConfig) -> Result<()> {
    if config.prd_files.is_empty() || !state_path(root).is_file() {
        return Ok(());
    }
    let progress = load(root)?;
    if !matches!(progress.status.as_str(), "blocked" | "failed") || !progress.matches_config(config)
    {
        return Ok(());
    }
    let Some(entry) = progress.entries.get(progress.next) else {
        return Ok(());
    };
    let _guard = super::projection::wake_lock(root)?;
    if Wake::load(root)?.is_none() {
        Wake {
            entry: entry.clone(),
            reference: CoordinatorConfigResolved::resolve(Some(config)).reference_branch,
            decisions: Default::default(),
            operator_requested: false,
            projection: None,
        }
        .save_locked(&ProjectPaths::from_root(root))?;
    }
    Ok(())
}
