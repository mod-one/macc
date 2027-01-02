//! Report the durable task retry number alongside the local runner attempt.
//! Read before the FSM mutates counters or clears the retained phase.
use crate::coordinator::model::TaskRegistry;

pub(super) struct Attempt {
    pub phase: String,
    local: usize,
    global: usize,
}

impl Attempt {
    pub fn capture(registry: &serde_json::Value, id: &str, local: usize) -> crate::Result<Self> {
        let snapshot = TaskRegistry::from_value(registry)?;
        let task = snapshot.find_task(id);
        let retries = task
            .map(|t| t.task_runtime.retries_count())
            .unwrap_or_default();
        Ok(Self {
            phase: task.map_or("dev", |t| t.current_phase()).to_owned(),
            local,
            global: retries.saturating_add(local),
        })
    }

    pub fn describe(&self, status: &str, explanation: Option<&str>, fallback: &str) -> String {
        let detail = explanation
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(fallback);
        format!(
            "status={status} attempt={} dispatch_attempt={} phase={} detail={}",
            self.global,
            self.local,
            self.phase,
            detail.split_whitespace().collect::<Vec<_>>().join(" ")
        )
    }
}

#[test]
fn three_dev_dispatches_have_distinct_task_numbers_and_keep_the_actual_reason() {
    for retries in 0..=2 {
        let registry = serde_json::json!({"tasks":[{"id":"A","task_runtime":{"metrics":{"retries":retries}}}]});
        let note = Attempt::capture(&registry, "A", 1).unwrap().describe(
            "error_with_changes",
            Some("incomplete comparison"),
            "tool error",
        );
        assert_eq!(note,format!("status=error_with_changes attempt={} dispatch_attempt=1 phase=dev detail=incomplete comparison",retries+1));
    }
}
