//! Project an exact native review objection without changing its authority.
use crate::{
    coordinator::{decisions, model::TaskRegistry},
    Result,
};
pub(super) fn attach(
    root: &std::path::Path,
    registry: &mut serde_json::Value,
    task_id: &str,
) -> Result<()> {
    let mut tasks = TaskRegistry::from_value(registry)?;
    let Some(task) = tasks.find_task_mut(task_id) else {
        return Ok(());
    };
    if let Some(block) = decisions::review_compliance_for_task(root, task)? {
        // Keep the whole review objection and exact versions, not only the
        // first non-passing binding that supplied the phase's error string.
        let message = block.describe();
        task.task_runtime.last_error = Some(message.clone());
        task.task_runtime.last_error_message = Some(message.clone());
        task.task_runtime.unmet_preconditions = vec![message];
        task.task_runtime.extra.insert(
            decisions::COMPLIANCE_BLOCK_KEY.into(),
            serde_json::json!(block),
        );
    }
    *registry = tasks.to_value()?;
    Ok(())
}

/// Supply the fix with the exact native objections even on a new tool session.
pub(super) fn handoff(
    root: &std::path::Path,
    registry: &mut serde_json::Value,
    task_id: &str,
) -> Result<()> {
    let mut tasks = TaskRegistry::from_value(registry)?;
    let Some(task) = tasks.find_task_mut(task_id) else {
        return Ok(());
    };
    handoff_task(root, task)?;
    *registry = tasks.to_value()?;
    Ok(())
}

pub(super) fn handoff_task(
    root: &std::path::Path,
    task: &mut crate::coordinator::model::Task,
) -> Result<()> {
    let Some(pin) = task.task_runtime.extra.get("decision_context") else {
        return Ok(());
    };
    let (Some(plan), Some(attempt)) = (pin["plan_id"].as_str(), pin["attempt_id"].as_str()) else {
        return Ok(());
    };
    let store = decisions::Store::open(root)?;
    let Some(receipt) = store.review_receipt(plan, attempt)? else {
        return Ok(());
    };
    if receipt.completion_status == "changes_requested" && pin["digest"] == receipt.context_digest {
        let failures: std::collections::BTreeMap<_, _> = receipt
            .compliance
            .into_iter()
            .filter(|(_, c)| c.status == "fail")
            .collect();
        if !failures.is_empty() {
            task.task_runtime.extra.insert(
                "review_objections".into(),
                serde_json::json!({"attempt":attempt,"findings":failures}),
            );
        }
    }
    Ok(())
}
