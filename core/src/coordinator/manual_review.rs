//! A salvage hold is orthogonal to the original failure and to reviewer slots.
use super::model::Task;
use crate::{MaccError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ManualReviewHold {
    pub id: String,
    pub held_at: String,
    pub reason: String,
    pub binding: Value,
}

impl Task {
    fn review_binding(&self) -> Value {
        let rt = &self.task_runtime;
        json!({
            "task": self.id, "claim": rt.claim_id, "run": rt.run_id,
            "epoch": rt.coordinator_epoch, "attempt": rt.attempt, "phase": rt.current_phase,
            "assignee": self.assignee, "worktree": self.worktree, "tool": self.tool,
            "error": rt.last_error_code, "origin": rt.last_error_origin
        })
    }

    pub fn manual_review_held(&self) -> bool {
        self.task_runtime.manual_review_hold.is_some()
    }

    pub(crate) fn hold_for_review(&mut self, now: &str) {
        let rt = &self.task_runtime;
        self.task_runtime.manual_review_hold = Some(ManualReviewHold {
            id: uuid::Uuid::new_v4().to_string(),
            held_at: now.into(),
            reason: rt
                .last_error
                .as_deref()
                .or(rt.last_error_message.as_deref())
                .or(rt.result_explanation.as_deref())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Operator requested preservation of failed work")
                .to_owned(),
            binding: self.review_binding(),
        });
        self.touch_state_changed(now);
    }

    pub(crate) fn review_instructions(&self) -> String {
        let Some(hold) = &self.task_runtime.manual_review_hold else {
            return String::new();
        };
        format!("Manual review hold {} since {} on branch {}. {}. Inspect the retained work before running `macc failure release {} --hold {} --evidence \"<review findings>\"`. Release preserves the original failure.",
            hold.id, hold.held_at, self.branch().unwrap_or("(unassigned)"), hold.reason, self.id, hold.id)
    }

    pub(crate) fn require_released(&self) -> Result<()> {
        if self.manual_review_held() {
            return Err(MaccError::Validation(format!(
                "Task {} is held for manual review. See `macc failure show {}`.",
                self.id, self.id
            )));
        }
        Ok(())
    }

    pub(crate) fn matches_review_hold(&self, id: &str) -> bool {
        self.state == "blocked"
            && self
                .task_runtime
                .manual_review_hold
                .as_ref()
                .is_some_and(|hold| {
                    !id.is_empty() && hold.id == id && hold.binding == self.review_binding()
                })
    }

    pub(crate) fn check_release(&self, id: &str, evidence: &str) -> Result<()> {
        if evidence.trim().is_empty() || !self.matches_review_hold(id) {
            return Err(MaccError::Validation(format!(
                "Release requires review evidence and the current hold for the same retained assignment. See `macc failure show {}`.", self.id
            )));
        }
        Ok(())
    }

    pub(crate) fn release_review(&mut self, id: &str, evidence: &str, now: &str) -> Result<()> {
        self.check_release(id, evidence)?;
        let hold = self.task_runtime.manual_review_hold.take();
        self.task_runtime.extra.insert(
            "last_manual_review".into(),
            json!({"hold":hold,"evidence":evidence.trim(),"reviewed_at":now}),
        );
        self.touch_state_changed(now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::{
        engine::{build_advance_actions, AdvanceTaskAction},
        model::TaskRegistry,
    };

    #[test]
    fn hold_is_assignment_bound_and_independent_work_can_advance() {
        let mut registry = TaskRegistry::from_value(&json!({"tasks":[
            {"id":"A","state":"blocked","task_runtime":{"claim_id":"current","current_phase":"fix"}},
            {"id":"B","state":"changes_requested"}
        ]})).unwrap();
        let a = &mut registry.tasks[0];
        a.hold_for_review("now");
        let id = a
            .task_runtime
            .manual_review_hold
            .as_ref()
            .unwrap()
            .id
            .clone();
        a.task_runtime.claim_id = Some("other".into());
        assert!(a.release_review(&id, "reviewed", "then").is_err());
        assert!(a.manual_review_held());
        a.task_runtime.claim_id = Some("current".into());
        // Even a conflicting legacy workflow hint must not schedule this worker.
        a.state = "changes_requested".into();
        let plan = build_advance_actions(
            &registry.to_value().unwrap(),
            &Default::default(),
            "2026-12-29T10:00:00Z",
            Some(1),
            &Default::default(),
            true,
        )
        .unwrap();
        assert!(
            matches!(plan.as_slice(), [AdvanceTaskAction::RunPhase{task_id,mode:"fix",..}] if task_id=="B")
        );
    }
}
