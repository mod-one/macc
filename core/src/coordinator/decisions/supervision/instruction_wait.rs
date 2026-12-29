//! A stopped coordinator may never observe the pending instruction. Preserve its
//! exact target in the decision journal, not by mutating a live registry snapshot.
use super::*;
use crate::coordinator::model::Task;

const EVENT: &str = "supervisor.instruction.target";

fn retained_revision(task: &Task) -> String {
    // Contract fields may change through the approved patch. Invocation, ownership,
    // failure and preserved phase must still be exactly those the operator saw.
    digest(
        &json!({"id":task.id,"state":task.state,"runtime":task.task_runtime,
        "worktree":task.worktree,"tool":task.tool,"assignee":task.assignee,
        "claimed_at":task.claimed_at,"review":task.review,"gate":task.gate}),
    )
}

impl Store {
    pub(crate) fn record_instruction_target(
        &mut self,
        plan: &Plan,
        decision: &Decision,
        task: &Task,
    ) -> crate::Result<()> {
        let _lock = self.mutation_lock()?;
        let current = registry_for_plan(&self.root, plan)?;
        let current = current
            .find_task(&task.id)
            .ok_or_else(|| error("Instruction target disappeared"))?;
        if current.state != "blocked"
            || retained_revision(current) != retained_revision(task)
            || current
                .task_runtime
                .pid
                .is_some_and(crate::coordinator::helpers::is_pid_running)
        {
            return Err(error(
                "Instruction target changed; review its current blocked invocation",
            ));
        }
        let binding = json!({"decision_id":decision.id,"decision_version":decision.version,
            "request_digest":digest(&decision.request),
            "plan_id":plan.id,"graph_version":plan.graph_version,"task_id":task.id,
            "contract_digest":super::checkpoints::contract_digest(&plan.graph, &task.id)?,
            "retained_revision":retained_revision(task),"blocked_on_external":task.blocked_on_external});
        if let Some(existing) = self
            .events(&plan.id)?
            .into_iter()
            .find(|event| event["kind"] == EVENT && event["payload"]["decision_id"] == decision.id)
        {
            // An idempotent resend must never attach an older authorization to new work.
            if existing["payload"]["retained_revision"] != binding["retained_revision"] {
                return Err(error(
                    "The previous instruction belongs to a different retained invocation",
                ));
            }
            return Ok(());
        }
        let tx = sql(self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
        event(&tx, &plan.id, EVENT, &binding)?;
        sql(tx.commit())
    }

    pub(crate) fn restore_applied_instruction_wait(
        &self,
        plan: &Plan,
        task: &mut Task,
    ) -> crate::Result<bool> {
        if task.state != "blocked"
            || task.task_runtime.extra.contains_key("decision_wait")
            || task.task_runtime.last_error_code.as_deref() == Some("E905")
            || task.is_human_approval_gate()
            || task
                .task_runtime
                .pid
                .is_some_and(crate::coordinator::helpers::is_pid_running)
        {
            return Ok(false);
        }
        if let Some(answer) = self.retained_owner_answer(plan, task)? {
            PendingDecision::for_task(&answer, &task.id).record_binding(&mut task.task_runtime);
            return Ok(true);
        }
        let revision = retained_revision(task);
        let target: Option<String> = sql(self.db.query_row(
            "SELECT payload FROM events WHERE plan_id=?1 AND kind=?2 AND json_extract(payload,'$.task_id')=?3 AND json_extract(payload,'$.retained_revision')=?4 ORDER BY seq DESC LIMIT 1",
            rusqlite::params![plan.id,EVENT,task.id,revision], |row| row.get(0)
        ).optional())?;
        let Some(target) = target else {
            return Ok(false);
        };
        let binding: Value = decode(&target)?;
        let after = json!({"plan_id":plan.id,"graph_version":plan.graph_version,
            "contract_digest":super::checkpoints::contract_digest(&plan.graph,&task.id)?});
        let Some(transition) =
            reviewed_checkpoint_transition(&self.root, &task.id, &binding, &after)?
        else {
            return Ok(false);
        };
        // A declared precondition can change only through this reviewed graph.
        // An independent operator block must never be cleared by an older reply.
        let external = |graph: &Value| -> crate::Result<Value> {
            let node = super::super::graph::task(graph, &task.id)?;
            let block: Option<crate::coordinator::model::ExternalTaskBlock> =
                serde_json::from_value(node["blocked_on_external"].clone())
                    .map_err(|e| error(e.to_string()))?;
            Ok(json!(block))
        };
        if binding["blocked_on_external"] != external(&transition.before_graph)?
            || json!(task.blocked_on_external) != external(&transition.after_graph)?
        {
            return Ok(false);
        }
        let job = self
            .supervisor_responses()?
            .into_iter()
            .find(|job| transition.receipt["response_id"] == job.id);
        let Some(job) = job else {
            return Ok(false);
        };
        let Some(decision) = self.applied_instruction_origin(job, &binding)? else {
            return Ok(false);
        };
        let pending = PendingDecision {
            id: decision.id,
            version: decision.version,
            status: decision.status,
            task_id: task.id.clone(),
            owner_task_id: decision.request.task_id,
            question: decision.request.question,
            action: decision
                .request
                .intervention
                .as_ref()
                .map(|i| i.action.clone()),
            inaccessible_reason: decision
                .request
                .intervention
                .as_ref()
                .map(|i| i.inaccessible_reason.clone()),
        };
        // Bind only. The existing sync path still verifies checkpoints, reconciles
        // retained Git work and chooses its preserved phase before changing state.
        pending.record_binding(&mut task.task_runtime);
        Ok(true)
    }

    /// Follow only native, completed clarification links. A newer answer to the
    /// same immutable request may replace the first answer, never its target.
    fn applied_instruction_origin(
        &self,
        mut job: SupervisedResponse,
        binding: &Value,
    ) -> crate::Result<Option<Decision>> {
        let policy = policy(&self.root)?;
        let mut seen = std::collections::BTreeSet::new();
        loop {
            if !seen.insert(job.id.clone())
                || binding["plan_id"].as_str() != Some(job.plan_id.as_str())
                || job.status != "applied"
                || job.applied_at.is_none()
                || job.acknowledged_at.is_none()
                || job.delivered_at.is_none()
                || job.policy_digest != digest(&policy)
            {
                return Ok(None);
            }
            let decision = self.decision(&job.decision_id)?;
            let reconciled_here = self.check_project_instruction_response(&job)?
                && self.project_instruction_reconciled_for_plan(
                    &decision,
                    &self.plan(&job.plan_id)?,
                )?;
            if (!reconciled_here
                && (decision.status != "resolved"
                    || Some(decision.version) != job.answer_version.checked_add(1)))
                || decision.request != job.original.request
                || decision.resolution != job.original.resolution
            {
                return Ok(None);
            }
            self.verify_human_binding(&decision, &policy)?;
            if binding["decision_id"] == decision.id {
                return Ok((binding["request_digest"] == digest(&decision.request)
                    && binding["decision_version"]
                        .as_u64()
                        .is_some_and(|version| job.answer_version > version))
                .then_some(decision));
            }
            let Some(parent_id) = decision
                .request
                .topic
                .as_deref()
                .and_then(|topic| topic.strip_prefix(PREFIX))
            else {
                return Ok(None);
            };
            let parent = self.supervised_response(parent_id)?;
            if decision.requester_origin != "supervisor_reconciliation"
                || decision.request.kind != "clarification"
                || parent.proposal_decision_id.as_deref() != Some(&decision.id)
                || !parent
                    .proposal
                    .as_ref()
                    .is_some_and(|p| p.action == SupervisorResponseAction::Clarify)
            {
                return Ok(None);
            }
            job = parent;
        }
    }
}
