//! Keep a PRD with an unavailable prerequisite open while independent PRDs run.
use super::*;
use crate::{
    config::{CoordinatorConfig, CoordinatorConfigResolved},
    coordinator::{decisions, model::TaskRegistry},
    ProjectPaths,
};
use std::collections::{BTreeMap, BTreeSet};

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
        || decision.status == "rejected"
            && decision.request.kind == "intervention"
            && decision
                .resolution
                .as_ref()
                .is_some_and(|r| r.outcome == "reject" && r.origin.starts_with("human_"))
}

fn ids(
    root: &Path,
    progress: &Progress,
    registry: &TaskRegistry,
) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
    let store = if registry.tasks.iter().any(|t| {
        t.state == "blocked" && crate::coordinator::phase_diagnostics::decision_wait_id(t).is_some()
    }) {
        decisions::Store::inspect_registered(root)?
    } else {
        None
    };
    let first = first_open(progress);
    let queued: HashSet<_> = progress
        .entries
        .iter()
        .skip(first)
        .flat_map(|entry| &entry.task_ids)
        .collect();
    let mut delivered: BTreeSet<_> = registry
        .external_merged_task_ids
        .iter()
        .filter(|id| !queued.contains(id))
        .cloned()
        .collect();
    let mut waiting = BTreeSet::new();
    for (&index, saved) in progress
        .continuity
        .parked
        .iter()
        .filter(|(index, _)| **index != progress.next)
        .chain(std::iter::once((&progress.next, registry)))
    {
        let Some(entry) = progress.entries.get(index) else {
            return Err(invalid("Invalid retained PRD index"));
        };
        for task in saved
            .tasks
            .iter()
            .filter(|task| entry.task_ids.contains(&task.id))
        {
            if task.satisfies_dependants() {
                delivered.insert(task.id.clone());
                continue;
            }
            // A Git commit alone cannot grant delivery to an incomplete task.
            delivered.remove(&task.id);
            if index != progress.next {
                waiting.insert(task.id.clone());
                continue;
            }
            if task.state != "blocked" {
                continue;
            }
            let Some(id) = crate::coordinator::phase_diagnostics::decision_wait_id(task) else {
                continue;
            };
            if let Some(store) = &store {
                let decision = store.decision(id)?;
                let plan = store.plan(&decision.plan_id)?;
                if unavailable(&decision)
                    && decision.request.task_id == task.id
                    && saved
                        .extra
                        .get("decision_plan_id")
                        .and_then(Value::as_str)
                        .is_none_or(|id| id == plan.id)
                    && plan_matches(root, &plan, entry)
                {
                    waiting.insert(task.id.clone());
                }
            }
        }
    }
    for &index in &progress.continuity.delivered {
        let entry = progress
            .entries
            .get(index)
            .ok_or_else(|| invalid("Invalid delivered PRD index"))?;
        let proof: TaskRegistry = serde_json::from_slice(&read(
            &root.join(format!(".macc/state/prd-queue-completed-{index}.json")),
        )?)
        .map_err(|e| invalid(e.to_string()))?;
        delivered.extend(
            proof
                .tasks
                .iter()
                .filter(|t| t.satisfies_dependants() && entry.task_ids.contains(&t.id))
                .map(|t| t.id.clone()),
        );
    }
    // Before the first parked entry, the ordinary cursor still proves delivery.
    for entry in progress.entries.iter().take(first) {
        delivered.extend(entry.task_ids.iter().cloned());
    }
    for (index, entry) in progress
        .entries
        .iter()
        .enumerate()
        .take(progress.next)
        .skip(first)
    {
        if progress.continuity.delivered.contains(&index)
            || progress.continuity.parked.contains_key(&index)
        {
            continue;
        }
        for id in &entry.task_ids {
            delivered.remove(id);
            waiting.insert(id.clone());
        }
    }
    Ok((delivered, waiting))
}

pub(super) fn first_open(progress: &Progress) -> usize {
    progress.continuity.floor.unwrap_or(progress.next)
}

pub(super) fn parkable(root: &Path, progress: &Progress, registry: &TaskRegistry) -> Result<bool> {
    let (delivered, mut waiting) = ids(root, progress, registry)?;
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
                && task
                    .dependencies
                    .iter()
                    .any(|dep| waiting.contains(dep) && !delivered.contains(dep))
            {
                changed |= waiting.insert(task.id.clone());
            }
        }
        if !changed {
            break;
        }
    }
    Ok(remaining.iter().all(|id| waiting.contains(id))
        && registry.tasks.iter().all(|t| {
            !t.is_active()
                && !t
                    .task_runtime
                    .pid
                    .is_some_and(crate::coordinator::helpers::is_pid_running)
        }))
}

pub(super) fn next_ready(
    root: &Path,
    progress: &Progress,
    registry: &TaskRegistry,
    start: usize,
) -> Result<Option<usize>> {
    let (delivered, waiting) = ids(root, progress, registry)?;
    for (index, entry) in progress.entries.iter().enumerate().skip(start) {
        if progress.continuity.delivered.contains(&index) {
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
        if prd.extra.get("requires_previous_prd_completion") == Some(&Value::Bool(true))
            && index > first_open(progress)
            && !progress.continuity.delivered.contains(&(index - 1))
        {
            continue;
        }
        let saved = progress.continuity.parked.get(&index);
        if prd.tasks.iter().any(|task| {
            (task.extra.get("decision_disposition").is_none())
                && task.blocked_on_external.is_none()
                && saved.and_then(|r| r.find_task(&task.id)).is_none_or(|t| {
                    !t.satisfies_dependants()
                        && (t.state == "todo"
                            || t.task_runtime.last_error_code.as_deref() == Some("E905"))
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
    let registry = progress
        .continuity
        .parked
        .get(&progress.next)
        .ok_or_else(|| invalid("Missing registry for incomplete PRD switch"))?;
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
    if progress.next >= progress.entries.len() {
        return Ok(false);
    }
    let registry = transition::registry(root, cfg)?;
    Ok(parkable(root, &progress, &registry)?
        && (decision_ready(root, &progress, &reference(cfg))?.is_some()
            || next_ready(root, &progress, &registry, progress.next + 1)?.is_some()))
}

pub fn decision_plan(root: &Path, id: &str) -> Result<(decisions::Store, decisions::Plan)> {
    let (store, active) = decisions::inspect_plan(root)?;
    let decision = store.decision(id)?;
    if store.decision_in_scope(&active, id).is_ok() {
        return Ok((store, active));
    }
    let plan = store.plan(&decision.plan_id)?;
    let progress = load(root)?;
    if plan.reference_branch == active.reference_branch && displays_plan(root, &progress, &plan) {
        return Ok((store, plan));
    }
    Err(decisions::error(
        "Decision is outside the active or retained PRD plans",
    ))
}

pub fn answer_plan(root: &Path, id: &str) -> Result<(decisions::Store, decisions::Plan)> {
    let (store, plan) = decision_plan(root, id)?;
    let progress = load(root)?;
    if !displays_plan(root, &progress, &plan) {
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
    reference: &str,
) -> Result<Option<usize>> {
    if progress.continuity.parked.is_empty() {
        return Ok(None);
    }
    let Some(store) = decisions::Store::inspect_registered(root)? else {
        return Ok(None);
    };
    for (&i, registry) in &progress.continuity.parked {
        for task in &registry.tasks {
            if let Some(id) = crate::coordinator::phase_diagnostics::decision_wait_id(task) {
                let d = store.decision(id)?;
                let plan = store.plan(&d.plan_id)?;
                if plan.reference_branch == reference
                    && plan.projected_version == plan.graph_version
                    && plan_matches(root, &plan, &progress.entries[i])
                    && registry
                        .extra
                        .get("decision_plan_id")
                        .and_then(Value::as_str)
                        .is_none_or(|id| id == plan.id)
                    && !unavailable(&d)
                    && matches!(
                        d.status.as_str(),
                        "resolved" | "superseded" | "awaiting_effects" | "investigating_requested"
                    )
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
        "prd_queue_stopped",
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
    let progress = load(root)?;
    let Some(entry) = progress.entries.get(progress.next) else {
        return Ok(());
    };
    if progress.continuity.is_empty()
        || !prd
            .canonicalize()
            .ok()
            .is_some_and(|path| root.join(&entry.path).canonicalize().ok().as_ref() == Some(&path))
    {
        return Ok(());
    }
    let (delivered, waiting) = ids(root, &progress, registry)?;
    registry.external_merged_task_ids = delivered;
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
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retained_tasks_are_never_delivery_credit_and_mixed_prds_can_progress() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(std::process::Command::new("git")
            .args(["init", "-qb", "main"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
        for (file, prd) in [
            ("a.json", json!({"tasks":[{"id":"A"},{"id":"DONE"}]})),
            ("b.json", json!({"tasks":[{"id":"B","dependencies":["A"]}]})),
            (
                "strict.json",
                json!({"requires_previous_prd_completion":true,"tasks":[{"id":"STRICT"}]}),
            ),
            (
                "mixed.json",
                json!({"tasks":[{"id":"C","dependencies":["B"]},{"id":"D","dependencies":["DONE"]}]}),
            ),
        ] {
            std::fs::write(root.join(file), prd.to_string()).unwrap();
        }
        let config = CoordinatorConfig {
            prd_files: ["a.json", "b.json", "strict.json", "mixed.json"]
                .map(str::to_owned)
                .to_vec(),
            reference_branch: Some("main".into()),
            decisions: Some(decisions::Policy {
                enabled: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut canonical = crate::config::CanonicalConfig::default();
        canonical.automation.coordinator = Some(config.clone());
        std::fs::create_dir_all(root.join(".macc")).unwrap();
        std::fs::write(root.join(".macc/macc.yaml"), canonical.to_yaml().unwrap()).unwrap();
        let mut progress = Progress {
            entries: validate(root, &config.prd_files).unwrap(),
            next: 1,
            ..Default::default()
        };
        let mut original: TaskRegistry = serde_json::from_value(json!({"tasks":[
            {"id":"A","state":"blocked","worktree":{"worktree_path":"/retained/worker","branch":"ai/worker"}},
            {"id":"DONE","state":"merged"}
        ]})).unwrap();
        let mut store = decisions::Store::open(root).unwrap();
        let plan = store
            .ensure_plan(root, Path::new("a.json"), "main", &original)
            .unwrap();
        let request: decisions::Request = serde_json::from_value(json!({
            "idempotency_key":"staging",
            "task_id":"A","kind":"intervention","question":"Provide staging?",
            "context":"No staging","recommendation":"Use staging",
            "investigated":["Checked host"],"risk":"high",
            "impact":{"evidence":["No staging configured"]},
            "intervention":{"action":"Connect staging","inaccessible_reason":"No access",
                "expected_result":"Endpoint available","verification":"Probe endpoint"},
            "options":[{"id":"unavailable","label":"Staging unavailable","intervention_response":"unable"}]
        })).unwrap();
        let policy = config.decisions.as_ref().unwrap();
        let request = store
            .submit(&plan, request, "agent:A", "agent", policy)
            .unwrap();
        let response = decisions::AnswerInput {
            text: "Staging unavailable".into(),
            option: Some("unavailable".into()),
            outcome: decisions::AnswerOutcome::Reject,
            ..Default::default()
        };
        let rejected = store
            .answer_details(&request.id, request.version, &response, "Operator", policy)
            .unwrap();
        original.tasks[0]
            .task_runtime
            .extra
            .insert("decision_wait".into(), rejected.id.into());
        progress.next = 0;
        assert!(parkable(root, &progress, &original).unwrap());
        assert_eq!(next_ready(root, &progress, &original, 1).unwrap(), Some(3));
        progress.next = 1;
        progress.continuity.parked.insert(0, original.clone());
        progress.continuity.floor = Some(0);
        let registry: TaskRegistry = serde_json::from_value(
            json!({"tasks":[{"id":"B","state":"todo","dependencies":["A"]}],
                "external_merged_task_ids":["A"]
            }),
        )
        .unwrap();
        assert!(parkable(root, &progress, &registry).unwrap());
        assert_eq!(next_ready(root, &progress, &registry, 2).unwrap(), Some(3));

        switch(
            &ProjectPaths::from_root(root),
            &config,
            &mut progress,
            registry,
            3,
            true,
        )
        .unwrap();
        assert_eq!(
            retained_tasks(root)
                .unwrap()
                .iter()
                .find(|t| t.id == "A")
                .unwrap()
                .worktree_path(),
            Some("/retained/worker")
        );
        let mut mixed: TaskRegistry = serde_json::from_value(json!({"tasks":[
            {"id":"C","state":"todo","dependencies":["B"]},{"id":"D","state":"todo","dependencies":["DONE"]}
        ],"external_merged_task_ids":["A","B"]})).unwrap();
        sync_dependencies(root, &root.join("mixed.json"), &mut mixed).unwrap();
        assert_eq!(
            mixed.external_merged_task_ids,
            BTreeSet::from(["DONE".into()])
        );
        crate::coordinator::task_selector::reconcile_task_blocks(&mut mixed, "now");
        assert_eq!(mixed.find_task("C").unwrap().state, "blocked");
        assert_eq!(mixed.find_task("D").unwrap().state, "todo");

        // A crash after writing the cursor but before installing its registry
        // is recovered by the same path used at the next coordinator startup.
        progress.continuity.switching = true;
        progress.next = 0;
        save(root, &progress).unwrap();
        finish_switch(
            &ProjectPaths::from_root(root),
            &config,
            &mut load(root).unwrap(),
        )
        .unwrap();
        let restored = transition::registry(root, &config).unwrap();
        assert_eq!(restored.tasks, original.tasks);
        assert!(load(root).unwrap().continuity.parked.contains_key(&1));
        progress.next = 3;
        assert_eq!(record_delivery(&mut progress), 0);
        progress.next = 0;
        assert_eq!(record_delivery(&mut progress), 1);
        assert_eq!(progress.completed_count(), 2);
    }
}

pub(super) fn record_delivery(progress: &mut Progress) -> usize {
    let mut floor = first_open(progress);
    progress.continuity.delivered.insert(progress.next);
    while progress.continuity.delivered.remove(&floor) {
        floor += 1;
    }
    progress.continuity.floor = Some(floor);
    floor
}
