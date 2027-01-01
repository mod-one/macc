//! Owner clarifications can arrive after a failed worker has released its phase.
//! Recover only the exact invocation and publication, never an unrelated E902.
use super::*;
use crate::coordinator::{model::Task, phase_diagnostics};

impl Store {
    // Bind the question to the graph on which it was recorded. The request's
    // subject alone does not include transitive dependencies.
    pub(super) fn question_version(&self, d: &Decision) -> crate::Result<Option<u64>> {
        sql(self
            .db
            .query_row(
                "SELECT CASE WHEN kind='plan.imported' THEN json_extract(payload,'$.graph_version')
                         ELSE json_extract(payload,'$.version') END
             FROM events WHERE plan_id=?1 AND kind IN ('plan.imported','graph.patch.committed')
             AND seq < (SELECT min(seq) FROM events WHERE plan_id=?1 AND kind='decision.requested'
                        AND json_extract(payload,'$.id')=?2)
             ORDER BY seq DESC LIMIT 1",
                rusqlite::params![d.plan_id, d.id],
                |r| r.get(0),
            )
            .optional())
    }

    /// Both diagnosis and duplicate suppression must use this same proof.
    pub fn applicable_owner_answers(
        &self,
        plan: &Plan,
        task: &str,
    ) -> crate::Result<Vec<Decision>> {
        let current = self.plan(&plan.id)?;
        if current.graph_version != plan.graph_version || current.graph != plan.graph {
            return Err(error("Owner answer lookup requires the current plan"));
        }
        let mut answers = Vec::new();
        let mut candidates = self
            .decisions(&plan.id)?
            .into_iter()
            .filter(|d| {
                d.is_owner_question() && d.request.task_id == task && d.status == "resolved"
            })
            .peekable();
        if candidates.peek().is_none() {
            return Ok(answers);
        }
        let jobs = self.response_jobs(Some(&plan.id), false)?;
        let p = policy(&self.root)?;
        for d in candidates {
            if !checkpoints::valid_owner_answer(&d, &p) {
                continue;
            }
            if let Some(job) = jobs.iter().rev().find(|job| {
                job.decision_id == d.id
                    && job.status == "applied"
                    && job.proposal.as_ref().is_some_and(|p| p.patch.is_some())
            }) {
                if !checkpoints::owner_publication(self, plan, job, &p)? {
                    continue;
                }
            } else {
                let Some(start) = self.question_version(&d)? else {
                    continue;
                };
                if !d.current_owner_answer(plan)
                    || !checkpoints::unchanged_since(self, plan, start, task)?
                {
                    continue;
                }
            }
            self.verify_human_binding(&d, &p)?;
            answers.push(d);
        }
        Ok(answers)
    }

    /// The coordinator may have stopped before it observed the question. Use
    /// the native attempt binding, including its transitive contract digest.
    pub fn retained_owner_answer(
        &self,
        plan: &Plan,
        task: &Task,
    ) -> crate::Result<Option<Decision>> {
        let rt = &task.task_runtime;
        if task.state != "blocked"
            || !(phase_diagnostics::retained_fix_obstacle(task)
                || (phase_diagnostics::unfinished_delivery(task)
                    && rt.unmet_preconditions.is_empty()))
            || !task.has_worktree_attached()
            || task.is_human_approval_gate()
            || task.blocked_on_external.is_some()
            || !rt.resume_checks.is_empty()
            || rt.pid.is_some()
            || rt.extra.contains_key("decision_wait")
        {
            return Ok(None);
        }
        let Some(ctx) = rt.extra.get("decision_context") else {
            return Ok(None);
        };
        let Some(base) = ctx["graph_version"].as_u64() else {
            return Ok(None);
        };
        if ctx["plan_id"] != plan.id
            || base >= plan.graph_version
            || rt
                .claim_id
                .as_deref()
                .is_none_or(|id| ctx["attempt_id"] != id)
            || ctx["phase"] != crate::coordinator::retained_reconciliation::retained_phase(task)
        {
            return Ok(None);
        }
        let old = checkpoints::historical_graph(self, &plan.id, base)?;
        let Some(transition) = reviewed_checkpoint_transition(
            &self.root,
            &task.id,
            ctx,
            &json!({
                "plan_id":plan.id,"graph_version":plan.graph_version,
                "contract_digest":checkpoints::contract_digest(&plan.graph,&task.id)?
            }),
        )?
        else {
            return Ok(None);
        };
        let Some(response) = transition.receipt["response_id"].as_str() else {
            return Ok(None);
        };
        let job = self.supervised_response(response)?;
        if !job.original.is_owner_question()
            || job.original.request.task_id != task.id
            || ctx["contract_digest"] != checkpoints::contract_digest(&old, &task.id)?
            || !crate::session_store::checkpoints::recovery::has_task_checkpoint(
                &self.root, &task.id,
            )?
            || pending_for_task(&self.root, &task.id)?.is_some()
        {
            return Ok(None);
        }
        Ok(self
            .applicable_owner_answers(plan, &task.id)?
            .into_iter()
            .find(|answer| answer.id == job.decision_id))
    }
}
