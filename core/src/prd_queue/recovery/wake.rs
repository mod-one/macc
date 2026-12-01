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
}

impl Wake {
    pub(super) fn save(&self, paths: &ProjectPaths) -> Result<()> {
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
                "resolved" | "superseded" | "awaiting_effects" | "investigating_requested"
            ) || (continuity::unavailable(&decision) && {
                let paths = ProjectPaths::from_root(root);
                let canonical = crate::load_canonical_config(&paths.config_path)?;
                match canonical.automation.coordinator {
                    Some(cfg) => continuity::can_continue(root, &cfg)?,
                    None => false,
                }
            }) {
                ready.insert(id.clone());
            }
        }
        Ok(ready)
    }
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
    };
    // Publish before reading decision status so an answer racing this stop is observed.
    if ticket.decisions.is_empty() {
        cancel_wait(&paths.root)?;
        return Ok(false);
    }
    ticket.save(paths)?;
    let resolved = ticket.resolved_decisions(&paths.root)?;
    let retry = resolved.iter().any(|id| !handled.contains(id));
    handled.extend(resolved.iter().cloned());
    if !resolved.is_empty() {
        ticket.decisions.retain(|id| !resolved.contains(id));
        if ticket.decisions.is_empty() {
            cancel_wait(&paths.root)?;
        } else {
            ticket.save(paths)?;
        }
    }
    Ok(retry)
}

pub(crate) fn cancel_wait(root: &Path) -> Result<()> {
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
    let Some(ticket) = Wake::load(root)? else {
        return Ok(None);
    };
    let cfg = crate::load_canonical_config(&ProjectPaths::from_root(root).config_path)?;
    if !ticket.operator_requested && !cfg.automation.supervisor.unwrap_or_default().auto_restart {
        return Ok(None);
    }
    let progress = load(root)?;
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
    if !ticket.operator_requested
        && ticket.resolved_decisions(root)?.is_empty()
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
    let paths = ProjectPaths::from_root(root);
    resume_queue(&paths, None, Some(&ticket))
}
