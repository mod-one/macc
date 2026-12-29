//! Retry accounting for automatic decision recovery. A fingerprint only
//! suppresses work. It never grants authority to skip a validation.
use super::{digest, waiting, Plan, Policy};
use crate::coordinator::{
    model::Task, repair_handoff::checkout, retained_reconciliation, WorkflowState,
};
use crate::session_store::checkpoints::recovery;
use serde_json::{json, Value};
use std::path::Path;

mod capture;

const LIMIT: u64 = 3;
const REVISION: &str = "context_refresh_revision";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    Decision,
    Checkpoint,
    Finalize,
}

impl Stage {
    // Keep the existing on-disk checkpoint counters readable across upgrades.
    fn keys(self) -> (&'static str, &'static str) {
        match self {
            Self::Decision => ("decision_preview_attempts", "decision_preview_inputs"),
            Self::Checkpoint => ("context_refresh_attempts", "context_refresh_inputs"),
            Self::Finalize => ("handoff_finalize_attempts", "handoff_finalize_inputs"),
        }
    }

    fn clear(self, task: &mut Task) {
        let (attempts, inputs) = self.keys();
        let extra = &mut task.task_runtime.extra;
        extra.remove(attempts);
        extra.remove(inputs);
    }
}

const STAGES: [Stage; 3] = [Stage::Decision, Stage::Checkpoint, Stage::Finalize];

pub(super) fn clear(task: &mut Task) {
    for stage in STAGES {
        stage.clear(task);
    }
    task.task_runtime.extra.remove(REVISION);
}

pub(super) struct Budget<'a> {
    root: &'a Path,
    reference: &'a str,
    revision: Value,
    policy: &'a Policy,
}

impl<'a> Budget<'a> {
    pub(super) fn new(root: &'a Path, reference: &'a str, plan: &Plan, policy: &'a Policy) -> Self {
        Self {
            root,
            reference,
            revision: json!([plan.id, plan.graph_version, plan.decision_epoch]),
            policy,
        }
    }

    fn fingerprints(&self, task: &Task, stage: Stage) -> (String, String) {
        let target = (stage == Stage::Finalize).then(|| {
            crate::coordinator::repair_handoff::git(
                self.root,
                &[
                    "rev-parse",
                    "--verify",
                    &format!("refs/heads/{}", self.reference),
                ],
            )
            .ok()
        });
        let base = digest(&(
            self.policy,
            self.reference,
            retained_reconciliation::retained_phase(task),
            recovery::retry_inputs(self.root, task),
            target,
        ));
        let owner = match stage {
            Stage::Decision => None,
            Stage::Checkpoint | Stage::Finalize => recovery::retry_ownership(task),
        };
        let current = owner.map_or_else(|| base.clone(), |owner| digest(&(&base, owner)));
        (current, base)
    }

    // Check before even previewing the context. Reinstating decision_wait or
    // changing an error message must not trigger another expensive inspection.
    pub(super) fn throttled(&self, task: &mut Task) -> bool {
        if retained_reconciliation::discard_cached_checkout_wait(task)
            || task.task_runtime.extra.get(REVISION) != Some(&self.revision)
        {
            clear(task);
            return false;
        }
        // Old registries counted successful refreshes before attempting Git.
        // Retire that unscoped charge only when a Git refusal proves its origin.
        let extra = &task.task_runtime.extra;
        if extra.contains_key("retained_reconciliation_error")
            && !extra.contains_key("context_refresh_inputs")
        {
            Stage::Checkpoint.clear(task);
        }
        for stage in STAGES {
            let (attempts, inputs) = stage.keys();
            let extra = &task.task_runtime.extra;
            if extra
                .get(attempts)
                .and_then(Value::as_u64)
                .unwrap_or_default()
                < LIMIT
            {
                continue;
            }
            let (fingerprint, legacy) = self.fingerprints(task, stage);
            if let Some(saved) = extra.get(inputs) {
                if *saved != fingerprint {
                    if *saved != legacy {
                        stage.clear(task);
                        continue;
                    }
                    // Recheck the last unversioned ownership refusal once. Keep
                    // that check available across temporary reservation waits.
                    let recheck =
                        crate::coordinator::scoped_prd::publication::legacy_ownership_refusal(task);
                    let extra = &mut task.task_runtime.extra;
                    extra.insert(inputs.into(), json!(fingerprint));
                    if recheck {
                        extra.insert(attempts.into(), json!(LIMIT - 1));
                        continue;
                    }
                }
                if capture::reopen(self.root, task, stage) {
                    stage.clear(task);
                    continue;
                }
            } else {
                // Preserve exhausted legacy waits until the observed inputs change.
                task.task_runtime
                    .extra
                    .insert(inputs.into(), json!(fingerprint));
            }
            task.set_workflow_state(WorkflowState::Blocked);
            let rt = &mut task.task_runtime;
            rt.extra.remove("native_context_refresh");
            if rt.last_error_origin.as_deref() != Some("decision_context_refresh") {
                rt.set_last_error_details(
                    "E903",
                    "decision_context_refresh",
                    "DM_STALE: native context refresh retry budget exhausted; inspect checkpoint recovery diagnostics",
                );
            }
            return true;
        }
        false
    }

    pub(super) fn run(
        &self,
        task: &mut Task,
        stage: Stage,
        operation: impl FnOnce(&mut Task) -> crate::Result<()>,
    ) -> bool {
        let Err(cause) = operation(task) else {
            stage.clear(task);
            return true;
        };
        if crate::session_store::checkpoints::capture_wait(&cause) {
            task.set_workflow_state(WorkflowState::Blocked);
            waiting::record_refresh_failure(task, &cause);
            return false;
        }
        if checkout::temporary(&cause) {
            retained_reconciliation::defer_checkout(task, &cause);
            task.task_runtime
                .extra
                .entry("decision_wait".into())
                .or_insert_with(|| json!("context_refresh"));
            return false;
        }
        task.set_workflow_state(WorkflowState::Blocked);
        waiting::record_refresh_failure(task, &cause);
        // Temporary authority contention is independent of the retained files.
        if recovery::authority_timeout(self.root, task) {
            return false;
        }
        let (fingerprint, legacy) = self.fingerprints(task, stage);
        let (attempts, inputs) = stage.keys();
        let extra = &mut task.task_runtime.extra;
        let count = extra
            .get(attempts)
            .filter(|_| {
                extra
                    .get(inputs)
                    .is_some_and(|saved| *saved == fingerprint || *saved == legacy)
            })
            .and_then(Value::as_u64)
            .unwrap_or_default();
        extra.insert(REVISION.into(), self.revision.clone());
        extra.insert(attempts.into(), json!(count.saturating_add(1).min(LIMIT)));
        extra.insert(inputs.into(), json!(fingerprint));
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::decisions::{sync, tests::fixture};

    fn refuse(_: &mut Task) -> crate::Result<()> {
        Err(crate::MaccError::Validation("unchanged refusal".into()))
    }

    #[test]
    fn preview_failure_is_bounded_even_when_wait_is_reinstated() {
        let (tmp, _, plan, mut registry, policy) = fixture();
        let root = tmp.path();
        let budget = Budget::new(root, "main", &plan, &policy);
        let task = registry.find_task_mut("A").unwrap();
        for n in 1..=LIMIT {
            assert!(!budget.throttled(task));
            assert!(!budget.run(task, Stage::Decision, refuse));
            assert_eq!(task.task_runtime.extra["decision_preview_attempts"], n);
        }
        let before = task.clone();
        sync(root, &root.join("prd.json"), &mut registry).unwrap();
        let task = registry.find_task_mut("A").unwrap();
        assert_eq!(*task, before);
        task.task_runtime.claim_id = Some("new-attempt".into());
        assert!(!budget.throttled(task));
        assert!(!budget.run(task, Stage::Decision, refuse));
        assert_eq!(task.task_runtime.extra["decision_preview_attempts"], 1);
    }

    #[test]
    fn legacy_checkout_charges_and_authority_contention_do_not_spend_refresh_attempts() {
        let (tmp, _, plan, mut registry, policy) = fixture();
        let budget = Budget::new(tmp.path(), "main", &plan, &policy);
        let task = registry.find_task_mut("A").unwrap();
        let extra = &mut task.task_runtime.extra;
        extra.insert(REVISION.into(), budget.revision.clone());
        extra.insert("context_refresh_attempts".into(), json!(LIMIT));
        extra.insert("retained_reconciliation_error".into(), json!("Git refusal"));
        assert!(!budget.throttled(task));
        assert!(!task
            .task_runtime
            .extra
            .contains_key("context_refresh_attempts"));
        assert!(!budget.run(task, Stage::Checkpoint, refuse));
        for _ in 0..=LIMIT {
            assert!(!budget.throttled(task));
            assert!(!budget.run(task, Stage::Checkpoint, |_| {
                Err(crate::MaccError::Validation(
                    "MACC_SESSION_AUTHORITY_BUSY".into(),
                ))
            }));
            assert_eq!(task.task_runtime.extra["context_refresh_attempts"], 1);
        }
        assert!(!budget.run(task, Stage::Checkpoint, refuse));
        assert_eq!(task.task_runtime.extra["context_refresh_attempts"], 2);
    }

    #[test]
    fn successful_refresh_never_spends_or_resets_failed_finalization() {
        let (tmp, _, plan, mut registry, policy) = fixture();
        let budget = Budget::new(tmp.path(), "main", &plan, &policy);
        let task = registry.find_task_mut("A").unwrap();
        assert!(!budget.run(task, Stage::Checkpoint, refuse));
        for n in 1..=LIMIT {
            assert!(!budget.throttled(task));
            assert!(budget.run(task, Stage::Checkpoint, |_| Ok(())));
            assert!(!budget.run(task, Stage::Finalize, refuse));
            assert_eq!(task.task_runtime.extra["handoff_finalize_attempts"], n);
            assert!(!task
                .task_runtime
                .extra
                .contains_key("context_refresh_attempts"));
        }
        assert!(budget.throttled(task));
        let other = Budget::new(tmp.path(), "other", &plan, &policy);
        assert!(!other.throttled(task));
        assert!(other.run(task, Stage::Finalize, |_| Ok(())));
        assert!(!task
            .task_runtime
            .extra
            .contains_key("handoff_finalize_attempts"));
    }
}
