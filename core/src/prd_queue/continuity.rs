//! Keep a PRD with an unavailable prerequisite open while independent PRDs run.
use super::*;
use crate::coordinator::EventKind;
use crate::{
    config::{CoordinatorConfig, CoordinatorConfigResolved},
    coordinator::{decisions, model::TaskRegistry},
    ProjectPaths,
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) mod evidence;
use evidence::ids;

mod obligations;
mod resources;

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Continuity {
    pub(super) parked: BTreeMap<usize, TaskRegistry>,
    pub(super) delivered: BTreeSet<usize>,
    switching: bool,
    floor: Option<usize>,
}

impl Continuity {
    pub(super) fn is_switching(&self) -> bool {
        self.switching
    }
    pub(super) fn is_empty(&self) -> bool {
        self.floor.is_none()
            && self.parked.is_empty()
            && self.delivered.is_empty()
            && !self.switching
    }
}

fn plan_matches(root: &Path, plan: &decisions::Plan, entry: &Entry) -> bool {
    plan.source == entry.path
        || root
            .join(&entry.path)
            .strip_prefix(root)
            .ok()
            .and_then(Path::to_str)
            == Some(plan.source.as_str())
}

pub(super) fn unavailable(decision: &decisions::Decision) -> bool {
    let supervisor_owned = decision.status == "awaiting_supervisor"
        || decision.status == "awaiting_effects"
            && decision.resolution.as_ref().is_some_and(|resolution| {
                resolution
                    .response_mode
                    .is_none_or(|mode| mode == decisions::AnswerMode::Custom)
                    && !resolution.advisory
                    && matches!(resolution.outcome.as_str(), "" | "answer")
            });
    supervisor_owned
        || decision.status == "awaiting_publication"
        || decision.status == "pending_human"
            && decision.requires_human_renewal
            && !decision.publications.is_empty()
        || decision.request.kind == "intervention"
            && matches!(
                decision.status.as_str(),
                "blocked_external" | "pending_human"
            )
        || decision.status == "rejected"
            && decision.request.kind == "intervention"
            && decision
                .resolution
                .as_ref()
                .is_some_and(|r| r.outcome == "reject" && r.origin.starts_with("human_"))
}

pub(super) fn first_open(progress: &Progress) -> usize {
    progress.continuity.floor.unwrap_or(progress.next)
}

pub(super) fn parkable(root: &Path, progress: &Progress, registry: &TaskRegistry) -> Result<bool> {
    let (delivered, mut waiting) = ids(root, progress, registry)?;
    let reservations = resources::reserved(root, progress, registry, None)?;
    let entry = &progress.entries[progress.next];
    let remaining = incomplete_tasks(entry, registry);
    if remaining.is_empty() {
        return Ok(false);
    }
    loop {
        let mut changed = false;
        for task in &registry.tasks {
            let dependency_only = task.state == "todo"
                || task.task_runtime.last_error_code.as_deref() == Some("E905");
            if dependency_only
                && !task.has_worktree_attached()
                && (task
                    .dependencies
                    .iter()
                    .any(|dep| waiting.contains(dep) && !delivered.contains(dep))
                    || task.exclusive_resources.iter().any(|resource| {
                        reservations
                            .get(resource)
                            .is_some_and(|owner| owner != &task.id && waiting.contains(owner))
                    }))
            {
                changed |= waiting.insert(task.id.clone());
            }
        }
        if !changed {
            break;
        }
    }
    Ok(remaining.iter().all(|id| waiting.contains(id))
        && registry
            .tasks
            .iter()
            .chain(progress.continuity.parked.values().flat_map(|r| &r.tasks))
            .all(resources::idle))
}

pub(super) fn next_ready(
    root: &Path,
    progress: &Progress,
    registry: &TaskRegistry,
) -> Result<Option<usize>> {
    let (delivered, waiting) = ids(root, progress, registry)?;
    for (index, entry) in progress
        .entries
        .iter()
        .enumerate()
        .skip(first_open(progress))
    {
        if index == progress.next || progress.delivered_at(index) {
            continue;
        }
        let bytes = read(&root.join(&entry.path))?;
        if format!("{:x}", Sha256::digest(&bytes)) != entry.fingerprint {
            return Err(invalid(format!(
                "PRD changed during execution: {}",
                entry.path
            )));
        }
        let prd: crate::coordinator::model::PrdInput =
            serde_json::from_slice(&bytes).map_err(|e| invalid(e.to_string()))?;
        obligations::check(
            root,
            &root.join(&entry.path),
            &prd,
            progress.continuity.parked.get(&index),
        )?;
        if prd.extra.get("requires_previous_prd_completion") == Some(&Value::Bool(true))
            && index > first_open(progress)
            && !progress.continuity.delivered.contains(&(index - 1))
        {
            continue;
        }
        let saved = progress.continuity.parked.get(&index);
        let reservations = resources::reserved(root, progress, registry, Some(index))?;
        if prd.tasks.iter().any(|task| {
            let previous = saved.and_then(|r| r.find_task(&task.id));
            let mut effective = previous.cloned().unwrap_or_default();
            if task.blocked_on_external.is_some()
                || !effective.blocked_on_external.as_ref().is_some_and(|b| {
                    b.source == crate::coordinator::model::ExternalBlockSource::Operator
                })
            {
                effective.blocked_on_external = task.blocked_on_external.clone();
            }
            (task.extra.get("decision_disposition").is_none())
                && (effective.external_block_is_cleared()
                    || super::probes::observed_external(root, entry, &effective))
                && task
                    .exclusive_resources
                    .iter()
                    .all(|resource| !reservations.contains_key(resource))
                && previous.is_none_or(|t| {
                    !t.satisfies_dependants()
                        && (t.state == "todo"
                            || matches!(
                                t.task_runtime.last_error_code.as_deref(),
                                Some("E904" | "E905")
                            ))
                })
                && task
                    .dependencies
                    .iter()
                    .all(|id| delivered.contains(id) && !waiting.contains(id))
        }) {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

pub(super) fn switch(
    paths: &ProjectPaths,
    config: &CoordinatorConfig,
    progress: &mut Progress,
    registry: TaskRegistry,
    target: usize,
    park: bool,
) -> Result<()> {
    let (delivered, _) = ids(&paths.root, progress, &registry)?;
    let from = progress.next;
    progress.continuity.floor.get_or_insert(from);
    if park {
        progress.continuity.parked.insert(from, registry);
    }
    let mut restored = progress
        .continuity
        .parked
        .remove(&target)
        .unwrap_or_default();
    restored.external_merged_task_ids = delivered;
    // Keep the intended registry in the durable switch record until installation.
    progress.continuity.parked.insert(target, restored);
    progress.next = target;
    progress.continuity.switching = true;
    super::progress_store::save_refreshed(&paths.root, progress)?;
    finish_switch(paths, config, progress)
}

pub(super) fn finish_switch(
    paths: &ProjectPaths,
    config: &CoordinatorConfig,
    progress: &mut Progress,
) -> Result<()> {
    if !progress.continuity.switching {
        return Ok(());
    }
    let mut registry = progress
        .continuity
        .parked
        .get(&progress.next)
        .cloned()
        .ok_or_else(|| invalid("Missing registry for incomplete PRD switch"))?;
    // Never reinstall a stale reservation snapshot from an earlier switch.
    resources::install(&paths.root, progress, &mut registry)?;
    registry.recompute_resource_locks(&crate::coordinator::helpers::now_iso_coordinator());
    let mut args = Default::default();
    crate::service::coordinator_workflow::apply_storage_mode_args(
        &mut args,
        &Default::default(),
        Some(config),
    );
    crate::coordinator::state::coordinator_state_registry_save(
        &paths.root,
        &args,
        &registry.to_value()?,
    )?;
    progress.continuity.parked.remove(&progress.next);
    progress.continuity.switching = false;
    save(&paths.root, progress)
}

/// Undelivered tasks in parked PRDs stay outside the active scheduler, but
/// reserve their assignments and cannot be credited by Git history.
pub(crate) fn retained_tasks(root: &Path) -> Result<Vec<crate::coordinator::model::Task>> {
    Ok(load(root)?
        .continuity
        .parked
        .into_values()
        .flat_map(|r| r.tasks)
        .filter(|task| !task.satisfies_dependants())
        .collect())
}

pub(super) fn can_continue(root: &Path, cfg: &CoordinatorConfig) -> Result<bool> {
    let progress = load(root)?;
    Ok(progress.next_after_wait(root, cfg)?.is_some())
}

impl Progress {
    /// Preview the same handoff used by the live queue, without starting a worker.
    pub fn next_after_wait(&self, root: &Path, cfg: &CoordinatorConfig) -> Result<Option<&Entry>> {
        let reader = crate::coordinator_storage::CoordinatorReader::configured(
            &ProjectPaths::from_root(root),
            Some(cfg),
            &Default::default(),
        )?;
        self.next_after_wait_with_registry(root, cfg, &reader.registry()?)
    }

    pub(crate) fn next_after_wait_with_registry(
        &self,
        root: &Path,
        cfg: &CoordinatorConfig,
        registry: &TaskRegistry,
    ) -> Result<Option<&Entry>> {
        if self.continuity.is_switching()
            || self.next >= self.entries.len()
            || !self.entries.iter().map(|e| &e.path).eq(&cfg.prd_files)
            || !parkable(root, self, registry)?
        {
            return Ok(None);
        }
        Ok(continuation_target(root, self, registry, cfg)?.map(|i| &self.entries[i]))
    }
}

/// Called after the active entry has either been delivered or proven safe to park.
pub(super) fn continuation_target(
    root: &Path,
    progress: &Progress,
    registry: &TaskRegistry,
    config: &CoordinatorConfig,
) -> Result<Option<usize>> {
    if let Some(target) = decision_ready(root, progress, registry, &reference(config))? {
        return Ok(Some(target));
    }
    next_ready(root, progress, registry)
}

/// Record the same durable handoff whether the wait was just observed or
/// restored at startup. The caller has verified that the registry may be parked.
pub(super) fn continue_from_wait(
    paths: &ProjectPaths,
    config: &CoordinatorConfig,
    progress: &mut Progress,
    registry: &TaskRegistry,
    logger: Option<&dyn crate::coordinator::control_plane::CoordinatorLog>,
) -> Result<bool> {
    let Some(target) = continuation_target(&paths.root, progress, registry, config)? else {
        return Ok(false);
    };
    let entry = &progress.entries[progress.next];
    let detail = format!(
        "{} remains open ({}). Continuing with eligible work in PRD {}/{} ({}).",
        entry.path,
        incomplete_tasks(entry, registry).join(", "),
        target + 1,
        progress.entries.len(),
        progress.entries[target].path,
    );
    switch(paths, config, progress, registry.clone(), target, true)?;
    if let Some(log) = logger {
        log.note(detail.clone())?;
    }
    crate::coordinator::helpers::append_coordinator_event_with_severity(
        &paths.root,
        EventKind::PrdQueueContinued,
        "-",
        "run",
        "ready",
        &detail,
        "info",
    )?;
    Ok(true)
}

/// A durable project directive can always be withdrawn through native authority,
/// even if its source PRD is no longer configured. No other action inherits this.
pub fn revocation_plan(root: &Path, id: &str) -> Result<(decisions::Store, decisions::Plan)> {
    let store = decisions::Store::open(root)?;
    if store.is_project_instruction_root(id)? {
        let plan = store.plan(&store.decision(id)?.plan_id)?;
        return Ok((store, plan));
    }
    drop(store);
    decision_plan(root, id)
}

pub fn decision_plan(root: &Path, id: &str) -> Result<(decisions::Store, decisions::Plan)> {
    let (store, active) = decisions::inspect_plan(root)?;
    let decision = store.decision(id)?;
    if store.decision_in_scope(&active, id).is_ok() {
        return Ok((store, active));
    }
    let plan = store.plan(&decision.plan_id)?;
    let progress = load(root)?;
    if plan.reference_branch == active.reference_branch
        && (displays_plan(root, &progress, &plan) || store.is_project_instruction_decision(id)?)
    {
        return Ok((store, plan));
    }
    Err(decisions::error(
        "Decision is outside the active or retained PRD plans",
    ))
}

pub fn answer_plan(root: &Path, id: &str) -> Result<(decisions::Store, decisions::Plan)> {
    let (store, plan) = decision_plan(root, id)?;
    let progress = load(root)?;
    if !displays_plan(root, &progress, &plan) && !store.is_project_instruction_decision(id)? {
        let (store, active) = decisions::active_plan(root)?;
        store.decision_in_scope(&active, id)?;
        return Ok((store, active));
    }
    if store.projection_diff(root, &plan)?["changed"] == true {
        return Err(decisions::error(
            "Review this retained PRD's source changes before answering.",
        ));
    }
    Ok((store, plan))
}

pub(super) fn decision_ready(
    root: &Path,
    progress: &Progress,
    active: &TaskRegistry,
    reference: &str,
) -> Result<Option<usize>> {
    if progress.continuity.parked.is_empty() {
        return Ok(None);
    }
    let Some(store) = decisions::Store::inspect_registered(root)? else {
        return Ok(None);
    };
    for (&i, registry) in &progress.continuity.parked {
        let entry = progress
            .entries
            .get(i)
            .ok_or_else(|| invalid("Invalid retained PRD index"))?;
        for task in &registry.tasks {
            if evidence::registered_wait(root, entry, registry, task, Some((&store, reference)))?
                == Some(evidence::DecisionWait::Answered { projected: true })
            {
                let reservations = resources::reserved(root, progress, active, Some(i))?;
                if task
                    .exclusive_resources
                    .iter()
                    .all(|name| !reservations.contains_key(name))
                {
                    return Ok(Some(i));
                }
            }
        }
    }
    Ok(None)
}

pub(super) fn reference(config: &CoordinatorConfig) -> String {
    CoordinatorConfigResolved::resolve(Some(config)).reference_branch
}

pub(super) fn waiting(
    paths: &ProjectPaths,
    config: &CoordinatorConfig,
    progress: &mut Progress,
) -> Result<()> {
    let root = &paths.root;
    let entry = &progress.entries[progress.next];
    let detail = format!("{} remains open. Eligible independent PRDs have been processed; the queue is waiting for its remaining prerequisites.", entry.path);
    let auto_restart = crate::load_canonical_config(&paths.config_path)?
        .automation
        .supervisor
        .unwrap_or_default()
        .auto_restart;
    if auto_restart && super::recovery::arm_blocked_run(paths, config, entry, &mut BTreeSet::new())?
    {
        return Ok(());
    }
    let store = crate::coordinator_storage::SqliteStorage::new(
        crate::coordinator_storage::CoordinatorStoragePaths::from_project_paths(paths),
    );
    if let Some(mut run) = store.get_latest_coordinator_run()? {
        run.status = "blocked".into();
        run.stop_reason = Some(detail.clone());
        store.upsert_coordinator_run(&run)?;
    }
    progress.status = "blocked".into();
    let error = invalid(detail.clone());
    progress.reason = Some(error.to_string());
    save(root, progress)?;
    crate::coordinator::helpers::append_coordinator_event_with_severity(
        root,
        EventKind::PrdQueueStopped,
        "-",
        "run",
        "blocked",
        &detail,
        "warning",
    )?;
    Err(error)
}

pub(crate) fn sync_dependencies(
    root: &Path,
    prd: &Path,
    registry: &mut TaskRegistry,
) -> Result<()> {
    // Applied historical proposals must not silently dispatch a verification
    // whose unavailable environment was described only in prose.
    obligations::check_registry(root, prd, registry)?;
    let progress = load(root)?;
    registry.extra.remove("queue_resource_reservations");
    let Some(entry) = progress.entries.get(progress.next) else {
        return Ok(());
    };
    if !prd
        .canonicalize()
        .ok()
        .is_some_and(|path| root.join(&entry.path).canonicalize().ok().as_ref() == Some(&path))
    {
        return Ok(());
    }
    if progress.continuity.is_empty() {
        let mut waiting = BTreeSet::new();
        for (index, prior) in progress.entries.iter().take(progress.next).enumerate() {
            super::delivery::archived_credit(
                root,
                index,
                prior,
                &mut registry.external_merged_task_ids,
                &mut waiting,
            )?;
        }
        registry.extra.insert(
            "queue_blocked_dependencies".into(),
            serde_json::json!(waiting),
        );
        return Ok(());
    }
    let (delivered, waiting) = ids(root, &progress, registry)?;
    registry.external_merged_task_ids = delivered;
    resources::install(root, &progress, registry)?;
    let waiting: BTreeSet<_> = waiting
        .into_iter()
        .filter(|id| !entry.task_ids.contains(id))
        .collect();
    registry.extra.insert(
        "queue_blocked_dependencies".into(),
        serde_json::json!(waiting),
    );
    Ok(())
}

pub(crate) fn displays_plan(root: &Path, progress: &Progress, plan: &decisions::Plan) -> bool {
    progress.continuity.parked.keys().any(|&i| {
        progress
            .entries
            .get(i)
            .is_some_and(|entry| plan_matches(root, plan, entry))
    })
}

#[cfg(test)]
mod external_tests;
#[cfg(test)]
mod tests;
pub(super) fn record_delivery(progress: &mut Progress) -> usize {
    let mut floor = first_open(progress);
    progress.continuity.delivered.insert(progress.next);
    while progress.continuity.delivered.remove(&floor) {
        floor += 1;
    }
    progress.continuity.floor = Some(floor);
    floor
}
