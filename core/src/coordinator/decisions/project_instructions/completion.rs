//! A plan's reconciled instruction does not wait for unrelated PRD outcomes.
use super::*;

impl Store {
    pub(crate) fn project_instruction_reconciled_for_plan(
        &self,
        decision: &Decision,
        plan: &Plan,
    ) -> crate::Result<bool> {
        Ok(self
            .project_instruction_reconciliation(decision, plan)?
            .is_some())
    }

    pub(crate) fn project_instruction_reconciliation(
        &self,
        decision: &Decision,
        plan: &Plan,
    ) -> crate::Result<Option<Value>> {
        if decision.status != "awaiting_supervisor"
            || matches!(decision.request.kind.as_str(), "approval" | "authorization")
            || decision
                .resolution
                .as_ref()
                .is_none_or(|r| r.instruction_scope != InstructionScope::Project)
        {
            return Ok(None);
        }
        let Some(directive) = self
            .instruction_records()?
            .into_iter()
            .find(|d| d.original.id == decision.id && d.original.version == decision.version)
        else {
            return Ok(None);
        };
        self.validate_project_instruction(&directive)?;
        let Some(result) = self.project_instruction_plans()?.into_iter().find(|r| {
            r.directive_id == directive.id
                && r.directive_version == directive.version
                && r.plan_id.as_deref() == Some(&plan.id)
                && r.graph_digest == digest(&plan.graph)
                && r.source_error.is_none()
                && matches!(r.status.as_str(), "applied" | "no_change")
        }) else {
            return Ok(None);
        };
        let jobs = self.supervisor_responses()?;
        let Some(job) = jobs
            .iter()
            .find(|j| result.response_id.as_deref() == Some(&j.id))
        else {
            return Ok(None);
        };
        self.check_project_instruction_response(job)?;
        if plan.projected_version != plan.graph_version
            || self.projection_diff(&self.root, plan)?["changed"] == true
        {
            return Ok(None);
        }
        let receipt = json!({"decision_id":decision.id,"decision_version":decision.version,
            "plan_id":plan.id,"graph_version":plan.graph_version,"graph_digest":result.graph_digest,
            "response_id":job.id,"status":result.status,
            "meaning":"This plan's instruction has been reconciled; other plans may still be pending. No external evidence, approval or verification success is inferred."});
        if decision.request.kind != "intervention" {
            return Ok(Some(receipt));
        }
        // A replan may move implementation forward, but does not attest that
        // the original external intervention was performed. Context cannot do so.
        let mut current = job;
        let mut seen = std::collections::BTreeSet::new();
        while seen.insert(current.id.clone()) && seen.len() <= 64 {
            if current.status != "applied" {
                return Ok(None);
            }
            if current
                .proposal
                .as_ref()
                .is_some_and(|p| p.action == SupervisorResponseAction::Replan)
            {
                return Ok(Some(receipt));
            }
            let Some(next) = jobs.iter().find(|next| {
                Some(&next.decision_id) == current.proposal_decision_id.as_ref()
                    && next.plan_id == plan.id
                    && next.status == "applied"
            }) else {
                return Ok(None);
            };
            self.project_instruction_ancestry(next)?;
            current = next;
        }
        Ok(None)
    }
}
