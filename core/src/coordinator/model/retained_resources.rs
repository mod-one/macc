//! Preserve parked workers' exclusive resources when recomputing active locks.
use super::*;

impl ResourceLock {
    pub(crate) fn retained_owner(&self) -> Option<&str> {
        if self.claim_id != "retained-prd" {
            return None;
        }
        self.task_id
            .strip_prefix("retained-prd:")
            .filter(|id| !id.is_empty())
    }

    pub fn describe(&self, name: &str) -> String {
        match self.retained_owner() {
            Some(owner) => format!("{name} (retained PRD, task {owner})"),
            None => format!("{name} (task {})", self.task_id),
        }
    }

    fn excludes(&self, task: &Task) -> bool {
        !self.task_id.is_empty() && (self.task_id != task.id || self.retained_owner().is_some())
    }
}

impl TaskRegistry {
    pub fn conflicting_locks<'a>(
        &'a self,
        task: &'a Task,
    ) -> impl Iterator<Item = (&'a str, &'a ResourceLock)> {
        task.exclusive_resources
            .iter()
            .filter(|name| !name.is_empty())
            .filter_map(|name| {
                let lock = self.resource_locks.get(name)?;
                lock.excludes(task).then_some((name.as_str(), lock))
            })
    }
}

pub(super) fn restore(
    registry: &mut TaskRegistry,
    previous: &BTreeMap<String, ResourceLock>,
    now_iso: &str,
) {
    // Parked workers remain owners even though they are not in this PRD's
    // task list. These reservations are refreshed from durable queue state.
    if let Some(reserved) = registry
        .extra
        .get("queue_resource_reservations")
        .and_then(Value::as_object)
    {
        for (resource, owner) in reserved {
            let owner = owner
                .as_str()
                .filter(|id| !id.is_empty())
                .unwrap_or("invalid-retained-reservation");
            // Legacy PRDs can reuse a task ID. A foreign reservation must not
            // look like a lock owned by this PRD's same-named task.
            let task_id = format!("retained-prd:{owner}");
            registry.resource_locks.insert(
                resource.clone(),
                ResourceLock {
                    task_id: task_id.clone(),
                    claim_id: "retained-prd".into(),
                    locked_at: previous
                        .get(resource)
                        .filter(|lock| lock.task_id == task_id && lock.claim_id == "retained-prd")
                        .map(|lock| lock.locked_at.clone())
                        .unwrap_or_else(|| now_iso.into()),
                    ..Default::default()
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_same_named_task_cannot_borrow_a_parked_prds_resource() {
        use crate::coordinator::task_selector::{select_next_ready_task_typed, TaskSelectorConfig};
        let mut registry: TaskRegistry = serde_json::from_value(serde_json::json!({
            "tasks":[{"id":"A", "state":"todo", "exclusive_resources":["lab"]}],
            "queue_resource_reservations":{"lab":"A"}
        }))
        .unwrap();
        registry.recompute_resource_locks("now");
        let config = TaskSelectorConfig {
            default_tool: "codex".into(),
            max_parallel: 1,
            ..Default::default()
        };
        assert!(select_next_ready_task_typed(&registry, &config).is_none());
    }
}
