//! Presentation of recorded blocking causes, never a scheduling decision.
use crate::coordinator::{model::TaskRegistry, wait_attribution::DecisionWaits, WorkflowState};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlockedBreakdown {
    /// Root blocks other than declared external waits. Not necessarily failures.
    pub roots: usize,
    pub external_waits: usize,
    pub dependents: usize,
}

impl BlockedBreakdown {
    pub fn from_registry(registry: &TaskRegistry) -> Self {
        let waits = DecisionWaits::new(registry);
        let mut counts = Self::default();
        for task in registry
            .tasks
            .iter()
            .filter(|task| task.workflow_state() == Some(WorkflowState::Blocked))
        {
            if task.task_runtime.last_error_code.as_deref() == Some("E905")
                || waits.is_consumer(task)
            {
                counts.dependents += 1;
            } else if task.task_runtime.last_error_code.as_deref() == Some("E904")
                || !task.external_block_is_cleared()
                || waits.is_external_owner(task)
            {
                counts.external_waits += 1;
            } else {
                counts.roots += 1;
            }
        }
        counts
    }

    pub fn label(&self) -> String {
        format!(
            "{} root block(s), {} external wait(s), {} dependent task(s)",
            self.roots, self.external_waits, self.dependents
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn counts_partition_blocked_tasks_without_counting_a_supervisor_or_todo() {
        let registry = TaskRegistry::from_value(&json!({"tasks":[
            {"id":"ROOT", "state":"blocked", "task_runtime":{"last_error_code":"E903"}},
            {"id":"CHILD", "state":"blocked", "dependencies":["ROOT"], "task_runtime":{"last_error_code":"E905"}},
            {"id":"EXTERNAL", "state":"blocked", "task_runtime":{"last_error_code":"E904"}},
            {"id":"FUTURE", "state":"todo", "task_runtime":{"last_error_code":"E905"}},
            {"id":"DONE", "state":"merged"}
        ]})).unwrap();
        assert_eq!(
            BlockedBreakdown::from_registry(&registry),
            BlockedBreakdown {
                roots: 1,
                dependents: 1,
                external_waits: 1
            }
        );
    }

    #[test]
    fn shared_decision_consumers_are_not_independent_failures() {
        let registry = TaskRegistry::from_value(&json!({"tasks":[
            {"id":"ROOT", "state":"blocked", "task_runtime":{"last_error_code":"E903", "last_error_origin":"decisions", "decision_wait":"decision-1", "decision_wait_owner":"ROOT"}},
            {"id":"CHILD", "state":"blocked", "dependencies":["ROOT"], "task_runtime":{"last_error_code":"E903", "last_error_origin":"decisions", "decision_wait":"decision-1", "decision_wait_owner":"ROOT"}}
        ]})).unwrap();
        assert_eq!(
            BlockedBreakdown::from_registry(&registry),
            BlockedBreakdown {
                roots: 1,
                dependents: 1,
                external_waits: 0
            }
        );
    }
}
