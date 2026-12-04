//! Follow native response links; a topic or free-text claim alone conveys no scope.
use super::*;
use std::collections::BTreeSet;

pub(in crate::coordinator::decisions) struct ProjectResponseAncestry {
    pub directive: ProjectInstruction,
    pub responses: Vec<SupervisedResponse>,
}

impl Store {
    pub(in crate::coordinator::decisions) fn project_instruction_ancestry(
        &self,
        job: &SupervisedResponse,
    ) -> crate::Result<Option<ProjectResponseAncestry>> {
        let jobs = self.supervisor_responses()?;
        let mut current = job.clone();
        let mut seen = BTreeSet::new();
        let mut responses = Vec::new();
        let limit = policy(&self.root)?
            .investigation
            .max_rounds
            .saturating_add(1)
            .clamp(2, 64) as usize;
        loop {
            if !seen.insert(current.id.clone()) || seen.len() > limit {
                return Err(error("Project response ancestry contains a cycle or exceeds the clarification budget"));
            }
            responses.push(current.clone());
            if let Some(directive) = self.project_instruction_for_response(&current)? {
                self.check_project_instruction_response(&current)?;
                if !self.project_instruction_plan_configured(&self.plan(&job.plan_id)?)? {
                    return Err(error(
                        "Project response plan is no longer configured in the current project",
                    ));
                }
                for response in responses.iter().take(responses.len() - 1) {
                    self.check_project_continuation_revision(response)?;
                }
                return Ok(Some(ProjectResponseAncestry {
                    directive,
                    responses,
                }));
            }
            let Some(parent_id) = current
                .original
                .request
                .topic
                .as_deref()
                .and_then(|topic| topic.strip_prefix("supervisor-response:"))
            else {
                return Ok(None);
            };
            let parent = jobs
                .iter()
                .find(|candidate| candidate.id == parent_id)
                .ok_or_else(|| error("Supervisor response ancestry names an unknown parent"))?;
            if current.original.requester_origin != "supervisor_reconciliation"
                || current.original.id != current.decision_id
                || current.original.plan_id != job.plan_id
                || current.plan_id != job.plan_id
                || parent.plan_id != job.plan_id
                || parent.proposal_decision_id.as_deref() != Some(&current.decision_id)
                || parent.policy_digest != current.policy_digest
                || current.original.request.idempotency_key
                    != format!("supervisor-response:{}", parent.id)
            {
                return Err(error(
                    "Supervisor response ancestry is not a native same-plan continuation",
                ));
            }
            current = parent.clone();
        }
    }

    fn check_project_continuation_revision(&self, job: &SupervisedResponse) -> crate::Result<()> {
        let current = self.decision(&job.decision_id)?;
        if current.request != job.original.request || current.plan_id != job.plan_id {
            return Err(error("Project clarification contract or plan changed"));
        }
        // Completed links stay readable for aggregation, not for fresh effects.
        if matches!(job.status.as_str(), "applied" | "no_change")
            && current.version == job.answer_version + 1
            && matches!(current.status.as_str(), "resolved" | "blocked_external")
            && current.resolution == job.original.resolution
        {
            let p = policy(&self.root)?;
            if !p.enabled || digest(&p) != job.policy_digest {
                return Err(error("Project clarification policy changed"));
            }
            return self.verify_human_binding(&current, &p);
        }
        self.check_task_supervised_revision(job)
    }
}
