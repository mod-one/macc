//! Preserve parked workers' exclusive resources when recomputing active locks.
use super::*;

impl Task {
    pub(super) fn resource_generation(&self) -> BTreeMap<String, Value> {
        let rt = &self.task_runtime;
        let mut stamp = BTreeMap::new();
        if let Some(id) = &rt.run_id {
            stamp.insert("run_id".into(), Value::String(id.clone()));
        }
        if let Some(epoch) = rt.coordinator_epoch {
            stamp.insert("coordinator_epoch".into(), Value::from(epoch));
        }
        stamp
    }
}

impl ResourceLock {
    /// Old snapshots do not have a run stamp. Present fields must agree
    /// until the writer recomputes locks from the current assignments.
    pub(crate) fn matches_assignment(&self, task: &Task) -> bool {
        let rt = &task.task_runtime;
        let claim = rt
            .claim_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(rt.active_session_id.as_deref());
        self.task_id == task.id
            && claim.map_or_else(
                || self.claim_id == format!("unclaimed-{}", task.id),
                |c| c == self.claim_id,
            )
            && self.worktree_path == task.worktree_path().unwrap_or_default()
            && self
                .extra
                .get("run_id")
                .is_none_or(|v| v.as_str() == rt.run_id.as_deref())
            && self
                .extra
                .get("coordinator_epoch")
                .is_none_or(|v| v.as_i64() == rt.coordinator_epoch)
    }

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
