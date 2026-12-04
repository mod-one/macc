//! Older applied deferrals remain readable, but require a reviewed condition repair.
use super::*;
use crate::coordinator::model::PrdInput;

pub(super) fn check_registry(root: &Path, prd: &Path, registry: &TaskRegistry) -> Result<()> {
    // Do not infer deferral from prose or task names. Only the durable native
    // proposal identifies an actual outstanding deferred obligation.
    let definitions = PrdInput {
        tasks: registry
            .tasks
            .iter()
            .map(|task| crate::coordinator::model::PrdTaskInput {
                id: task.id.clone(),
                blocked_on_external: task.blocked_on_external.clone(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    check(root, prd, &definitions, Some(registry))
}

pub(super) fn check(
    root: &Path,
    prd: &Path,
    definitions: &PrdInput,
    runtime: Option<&TaskRegistry>,
) -> Result<()> {
    // Ordinary PRD validation also supports directories without Git or a
    // registered decision store. Do not initialize a store just to inspect it.
    if !root.join(".git").exists() && !root.join(".macc/persistent/control.sqlite").exists() {
        return Ok(());
    }
    let Some(store) = decisions::Store::inspect_registered(root)? else {
        return Ok(());
    };
    let config = crate::load_canonical_config(&ProjectPaths::from_root(root).config_path)?;
    let reference =
        CoordinatorConfigResolved::resolve(config.automation.coordinator.as_ref()).reference_branch;
    for response in store
        .supervisor_responses()?
        .into_iter()
        .filter(|r| r.status == "applied")
    {
        let Some(proposal) = response
            .proposal
            .filter(|p| !p.deferred_verifications.is_empty())
        else {
            continue;
        };
        let plan = store.plan(&response.plan_id)?;
        if plan.reference_branch != reference
            || root.join(&plan.source) != prd && Path::new(&plan.source) != prd
        {
            continue;
        }
        for deferred in &proposal.deferred_verifications {
            if runtime
                .and_then(|r| r.find_task(&deferred.task_id))
                .is_some_and(|t| t.satisfies_dependants())
            {
                continue;
            }
            let task = definitions.tasks.iter().find(|t| t.id == deferred.task_id);
            if task
                .and_then(|t| t.blocked_on_external.as_ref())
                .is_none_or(|b| b.validate().is_err())
            {
                if retired_or_revised(root, &store, &plan, &proposal, &deferred.task_id)? {
                    continue;
                }
                return Err(invalid(format!(
                    "Deferred verification '{}' from response '{}' is missing a valid structured resumption condition. Propose a reviewed repair adding blocked_on_external.reason and clears_when. No availability, evidence or delivery has been inferred",
                    deferred.task_id, response.id
                )));
            }
        }
    }
    Ok(())
}

fn retired_or_revised(
    root: &Path,
    store: &decisions::Store,
    plan: &decisions::Plan,
    proposal: &decisions::SupervisorResponseProposal,
    task: &str,
) -> Result<bool> {
    let Some(applied_version) = proposal
        .patch
        .as_ref()
        .and_then(|p| p.base_graph_version.checked_add(1))
    else {
        return Ok(false);
    };
    if plan.graph_version <= applied_version
        || plan.projected_version != plan.graph_version
        || store.projection_diff(root, plan)?["changed"] == true
    {
        return Ok(false);
    }
    let node = plan.graph["tasks"]
        .as_array()
        .and_then(|ts| ts.iter().find(|t| t["id"] == task));
    if node.is_some_and(|t| {
        matches!(
            t["decision_disposition"].as_str(),
            Some("disabled" | "superseded")
        )
    }) {
        return Ok(true);
    }
    if node.is_none_or(|t| t.get("blocked_on_external").is_some_and(|v| !v.is_null())) {
        return Ok(false);
    }
    // A newer unrelated patch is not permission to erase a missing condition.
    // Require an explicit, committed native removal for this exact task.
    Ok(store.events(&plan.id)?.iter().any(|event| {
        event["kind"] == "graph.patch.committed"
            && event["payload"]["version"]
                .as_u64()
                .is_some_and(|v| v > applied_version)
            && event["payload"]["patch"]["operations"]
                .as_array()
                .is_some_and(|ops| {
                    ops.iter().any(|op| {
                        op["op"] == "update_task"
                            && op["task_id"] == task
                            && op["changes"]
                                .get("blocked_on_external")
                                .is_some_and(Value::is_null)
                    })
                })
    }))
}
