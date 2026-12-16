//! Select a plan's runtime without installing a retained PRD as the active one.
use super::{invalid, load, Progress};
use crate::{
    config::{CanonicalConfig, CoordinatorConfigResolved},
    coordinator::{
        decisions::{self as dm, Plan},
        model::{Task, TaskRegistry},
    },
    ProjectPaths, Result,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};

mod dependencies;
pub(crate) use dependencies::validation_dependencies;

fn source_path(root: &Path, source: &str) -> Result<PathBuf> {
    let path = Path::new(source);
    let relative = path.strip_prefix(root).unwrap_or(path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(invalid(
            "Plan registry source must remain inside the project",
        ));
    }
    let mut resolved = root.to_path_buf();
    for part in relative
        .components()
        .filter(|part| *part != Component::CurDir)
    {
        resolved.push(part);
        if std::fs::symlink_metadata(&resolved).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(invalid("Plan registry source cannot traverse a symlink"));
        }
    }
    Ok(resolved)
}

fn owner(registry: &TaskRegistry) -> Option<&str> {
    registry
        .extra
        .get("decision_plan_id")
        .and_then(Value::as_str)
}

fn configuration(root: &Path) -> Result<CanonicalConfig> {
    let paths = ProjectPaths::from_root(root);
    if paths.config_path.exists() {
        crate::load_canonical_config(&paths.config_path)
    } else {
        Ok(CanonicalConfig::default())
    }
}

fn reference_matches(root: &Path, plan: &Plan) -> Result<CanonicalConfig> {
    let config = configuration(root)?;
    let reference =
        CoordinatorConfigResolved::resolve(config.automation.coordinator.as_ref()).reference_branch;
    if reference != plan.reference_branch {
        return Err(invalid(
            "Plan registry reference branch changed; review the plan before applying effects",
        ));
    }
    Ok(config)
}

fn select(root: &Path, plan: &Plan) -> Result<Option<(TaskRegistry, bool)>> {
    let config = reference_matches(root, plan)?;
    let source = source_path(root, &plan.source)?;
    let progress = load(root)?;
    if progress.continuity.is_switching() {
        return Err(invalid(
            "A PRD queue switch is incomplete; resume the queue before changing a plan",
        ));
    }
    let active = dm::registry(root)?;
    let selected = progress
        .entries
        .get(progress.next)
        .map(|entry| entry.path.clone())
        .unwrap_or_else(|| super::current(root, config.automation.coordinator.as_ref()).path);
    if owner(&active) == Some(plan.id.as_str())
        || owner(&active).is_none() && source_path(root, &selected)? == source
    {
        return Ok(Some((active, true)));
    }
    let matching = progress
        .continuity
        .parked
        .iter()
        .filter(|(index, registry)| {
            **index != progress.next
                && owner(registry) == Some(plan.id.as_str())
                && progress.entries.get(**index).is_some_and(|entry| {
                    source_path(root, &entry.path).is_ok_and(|path| path == source)
                })
        })
        .collect::<Vec<_>>();
    match matching.as_slice() {
        [(_, registry)] => Ok(Some(((*registry).clone(), false))),
        [] if progress.continuity.parked.iter().any(|(index, registry)| {
            owner(registry) == Some(plan.id.as_str()) || progress.entries.get(*index).is_some_and(|entry| source_path(root, &entry.path).is_ok_and(|path| path == source))
        }) => Err(invalid("Retained registry plan/source identity mismatch; refusing another PRD's task states")),
        [] => Ok(None),
        _ => Err(invalid("Multiple retained registries claim the same plan; repair queue identity before applying effects")),
    }
}

/// Strict read for effect preparation. Drift must be explicitly reconciled first.
pub fn registry_for_plan(root: &Path, plan: &Plan) -> Result<TaskRegistry> {
    let (registry, _) = select(root, plan)?.ok_or_else(|| {
        invalid(format!(
            "No active or retained registry matches plan {} ({}, reference {}).",
            plan.id, plan.source, plan.reference_branch
        ))
    })?;
    validate_source(root, plan, false)?;
    Ok(registry)
}

pub(crate) fn validate_source(
    root: &Path,
    plan: &Plan,
    allow_pending_projection: bool,
) -> Result<()> {
    let source = source_path(root, &plan.source)?;
    let bytes = super::read(&source)?;
    let graph: Value = serde_json::from_slice(&bytes).map_err(|e| invalid(e.to_string()))?;
    if dm::digest(&graph) != plan.source_digest {
        if allow_pending_projection && plan.projected_version < plan.graph_version {
            if let Some(store) = dm::Store::inspect_registered(root)? {
                let accepted = store.events(&plan.id)?.iter().any(|event| {
                    matches!(
                        event["kind"].as_str(),
                        Some("plan.imported" | "graph.patch.committed" | "graph.source.reconciled")
                    ) && event["payload"]
                        .get("graph")
                        .is_some_and(|known| dm::digest(known) == dm::digest(&graph))
                });
                if accepted {
                    return Ok(());
                }
            }
        }
        return Err(invalid(format!("Plan source drift for {}. Review and reconcile the changed PRD before preparing or applying effects.", plan.source)));
    }
    Ok(())
}

/// Preview/reconcile may inspect a changed source, but never a foreign runtime.
pub(crate) fn for_graph(root: &Path, plan: &Plan, supplied: &TaskRegistry) -> Result<TaskRegistry> {
    // Registered but never-run plans have no execution history. They remain
    // editable, without inheriting any active or retained task's runtime.
    let (mut current, active) = select(root, plan)?.unwrap_or_default();
    let supplied_matches =
        owner(supplied) == Some(plan.id.as_str()) || active && owner(supplied).is_none();
    if supplied_matches {
        current
            .external_merged_task_ids
            .extend(supplied.external_merged_task_ids.iter().cloned());
        // A caller may have fresher protected facts inside its owner-loop cycle.
        for task in &supplied.tasks {
            match current.find_task_mut(&task.id) {
                Some(saved)
                    if !saved.is_merged()
                        && (task.is_merged()
                            || task
                                .task_runtime
                                .pid
                                .is_some_and(crate::coordinator::helpers::is_pid_running)) =>
                {
                    *saved = task.clone()
                }
                None => current.tasks.push(task.clone()),
                _ => {}
            }
        }
    }
    // Future PRDs have no runtime yet. Queue identities validate references but
    // must never become merged credit or borrow another plan's execution state.
    let mut waiting: std::collections::BTreeSet<String> = current
        .queue_blocked_dependencies()
        .map(str::to_owned)
        .collect();
    waiting.extend(validation_dependencies(root)?.into_iter().filter(|id| {
        !current.external_merged_task_ids.contains(id)
            && !plan.graph["tasks"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|task| task["id"].as_str() == Some(id.as_str()))
    }));
    current
        .extra
        .insert("queue_blocked_dependencies".into(), json!(waiting));
    Ok(current)
}

/// Outbox hook: after writing the accepted PRD, update only its parked runtime
/// and queue entry. Never install it as the active coordinator registry.
pub fn project_registry(root: &Path, plan: &Plan, projected_bytes: &[u8]) -> Result<()> {
    let guard = super::progress_store::lock(root)?;
    reference_matches(root, plan)?;
    let source = source_path(root, &plan.source)?;
    let graph: Value =
        serde_json::from_slice(projected_bytes).map_err(|e| invalid(e.to_string()))?;
    if dm::digest(&graph) != plan.source_digest
        || dm::reference_source(root, plan)?.as_deref() != Some(projected_bytes)
    {
        return Err(invalid(
            "Plan projection changed before its runtime could be updated",
        ));
    }
    let mut progress = load(root)?;
    if progress.continuity.is_switching() {
        return Err(invalid(
            "Cannot project a plan during an incomplete PRD queue switch",
        ));
    }
    let matches: Vec<_> = progress
        .entries
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| {
            source_path(root, &entry.path)
                .is_ok_and(|p| p == source)
                .then_some(i)
        })
        .collect();
    let index = match matches.as_slice() {
        [] => return Ok(()),
        [index] => *index,
        _ => return Err(invalid("Ambiguous PRD source in queue projection")),
    };
    update_parked(&mut progress, index, plan)?;
    let previous = progress.entries[index].clone();
    progress.entries[index].fingerprint = format!("{:x}", Sha256::digest(projected_bytes));
    progress.entries[index].task_ids = graph["tasks"]
        .as_array()
        .ok_or_else(|| invalid("Plan projection requires tasks"))?
        .iter()
        .filter_map(|task| task["id"].as_str().map(str::to_owned))
        .collect();
    // A rewritten wake stays inert until this exact graph revision is acknowledged.
    super::recovery::reconcile_projected_wake(root, plan, &previous, &progress.entries[index])?;
    super::progress_store::save_locked(root, &progress, &guard)
}

/// A coordinator snapshot can predate an external projection. Reapply only
/// exact published contracts, never another writer's runtime or queue cursor.
pub(super) fn refresh_published_contracts(root: &Path, progress: &mut Progress) -> Result<()> {
    if progress.entries.is_empty() {
        return Ok(());
    }
    // Queue preparation can precede Git initialization. No decision or retained
    // invocation can be projected in that mode; real retained stores fail closed.
    if progress.continuity.is_empty()
        && !dm::policy(root)?.enabled
        && crate::git::git_common_dir(root).is_err()
    {
        return Ok(());
    }
    let Some(store) = dm::Store::inspect_registered(root)? else {
        return Ok(());
    };
    let reference =
        CoordinatorConfigResolved::resolve(configuration(root)?.automation.coordinator.as_ref())
            .reference_branch;
    for plan in store
        .plans()?
        .into_iter()
        .filter(|plan| plan.reference_branch == reference)
    {
        let source = source_path(root, &plan.source)?;
        let indices = progress
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                source_path(root, &entry.path)
                    .is_ok_and(|path| path == source)
                    .then_some(index)
            })
            .collect::<Vec<_>>();
        if indices.is_empty() {
            continue;
        }
        let bytes = match std::fs::read(&source) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(invalid(format!(
                    "Cannot inspect published PRD {}: {error}",
                    source.display()
                )))
            }
        };
        let Ok(graph) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if dm::digest(&graph) != plan.source_digest {
            continue;
        }
        for index in indices {
            if let Some(registry) = progress.continuity.parked.get(&index) {
                // A reset or another plan identity must not inherit old authority.
                if owner(registry) != Some(plan.id.as_str()) {
                    continue;
                }
            }
            update_parked(progress, index, &plan)?;
            let previous = progress.entries[index].clone();
            progress.entries[index].fingerprint = format!("{:x}", Sha256::digest(&bytes));
            progress.entries[index].task_ids = graph["tasks"]
                .as_array()
                .ok_or_else(|| invalid("Published PRD requires tasks"))?
                .iter()
                .filter_map(|task| task["id"].as_str().map(str::to_owned))
                .collect();
            if previous != progress.entries[index] {
                super::recovery::reconcile_projected_wake(
                    root,
                    &plan,
                    &previous,
                    &progress.entries[index],
                )?;
            }
        }
    }
    Ok(())
}

fn update_parked(progress: &mut Progress, index: usize, plan: &Plan) -> Result<()> {
    let switching = progress.continuity.is_switching();
    let Some(registry) = progress.continuity.parked.get_mut(&index) else {
        return Ok(());
    };
    if index == progress.next && !switching || owner(registry) != Some(plan.id.as_str()) {
        return Err(invalid(
            "Retained registry identity changed before graph projection",
        ));
    }
    let definitions: crate::coordinator::model::PrdInput =
        serde_json::from_value(plan.graph.clone()).map_err(|e| invalid(e.to_string()))?;
    for definition in definitions.tasks {
        let index = if let Some(index) = registry
            .tasks
            .iter()
            .position(|task| task.id == definition.id)
        {
            index
        } else {
            registry.tasks.push(Task {
                id: definition.id.clone(),
                state: "todo".into(),
                ..Default::default()
            });
            registry.tasks.len() - 1
        };
        let task = &mut registry.tasks[index];
        // Only contract fields change. Retained work, errors, gate observations
        // and phase history stay intact until the native resume controller acts.
        task.title = definition.title;
        task.priority = definition.priority;
        task.category = definition.category;
        task.scope = definition.scope;
        task.base_branch = definition.base_branch;
        task.coordinator_tool = definition.coordinator_tool;
        task.dependencies = definition.dependencies;
        task.exclusive_resources = definition.exclusive_resources;
        task.retained_resources = definition.retained_resources;
        if let Some(mut block) = definition.blocked_on_external {
            block.source = crate::coordinator::model::ExternalBlockSource::Prd;
            task.blocked_on_external = Some(block);
        } else if !task.blocked_on_external.as_ref().is_some_and(|block| {
            block.source == crate::coordinator::model::ExternalBlockSource::Operator
        }) {
            task.blocked_on_external = None;
        }
        task.gate = definition.gate;
        task.extra.retain(|key, _| {
            !matches!(
                key.as_str(),
                "description"
                    | "objective"
                    | "result"
                    | "steps"
                    | "notes"
                    | "decision_disposition"
                    | "replacement_task_id"
                    | "decision_refs"
            )
        });
        task.extra.extend(definition.extra);
    }
    registry
        .extra
        .insert("decision_plan_id".into(), json!(plan.id));
    Ok(())
}

#[cfg(test)]
mod tests;
