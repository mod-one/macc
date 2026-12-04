//! Inherited governance is a constraint, never an expansion of effect paths or approval.
use super::*;

pub(in crate::coordinator::decisions) struct GovernanceSubject {
    task_ids: Vec<String>,
    paths: Vec<String>,
    requirements: Vec<String>,
}

impl GovernanceSubject {
    pub(in crate::coordinator::decisions) fn matches(&self, rule: &GovernanceRule) -> bool {
        rule.task_prefixes
            .iter()
            .any(|prefix| self.task_ids.iter().any(|id| id.starts_with(prefix)))
            || rule.affected_paths.iter().any(|scope| {
                self.paths
                    .iter()
                    .any(|path| super::super::triage::overlap(scope, path))
            })
            || rule
                .requirement_refs
                .iter()
                .any(|reference| self.requirements.contains(reference))
    }
}

impl Store {
    pub(in crate::coordinator::decisions) fn project_instruction_governance(
        &self,
        request: &Request,
    ) -> crate::Result<Vec<GovernanceSubject>> {
        let Some(id) = request
            .topic
            .as_deref()
            .and_then(|topic| topic.strip_prefix("supervisor-response:"))
        else {
            return Ok(Vec::new());
        };
        let Some(job) = self
            .supervisor_responses()?
            .into_iter()
            .find(|job| job.id == id)
        else {
            return Ok(Vec::new());
        };
        let Some(lineage) = self.project_instruction_ancestry(&job)? else {
            return Ok(Vec::new());
        };
        let mut sources = Vec::new();
        // Include both the original operator request and all native clarification
        // requests; their rule selectors cannot disappear as the mandate evolves.
        for response in &lineage.responses {
            sources.push(self.governance_subject(
                &self.plan(&response.original.plan_id)?,
                &response.original.request,
            )?);
        }
        sources.push(self.governance_subject(&self.plan(&job.plan_id)?, request)?);
        Ok(sources)
    }

    fn governance_subject(
        &self,
        plan: &Plan,
        request: &Request,
    ) -> crate::Result<GovernanceSubject> {
        let mut subject = GovernanceSubject {
            task_ids: vec![request.task_id.clone()],
            paths: request.affected_paths.clone(),
            requirements: request.requirement_refs.clone(),
        };
        subject.task_ids.extend(
            request
                .affected_tasks
                .iter()
                .filter(|id| *id != "*")
                .cloned(),
        );
        for node in super::super::graph::tasks(&plan.graph)? {
            let Some(id) = node["id"].as_str() else {
                continue;
            };
            if request.scope == "project"
                || request.affected_tasks.iter().any(|id| id == "*")
                || subject.task_ids.iter().any(|task| task == id)
            {
                subject.task_ids.push(id.into());
                subject.paths.extend(
                    node.pointer("/change_scope/allowed_paths")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|path| path.as_str().map(str::to_owned)),
                );
                for field in ["requirement_refs", "requirements", "spec_refs"] {
                    subject.requirements.extend(
                        node[field]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|reference| {
                                reference
                                    .as_str()
                                    .or_else(|| reference["id"].as_str())
                                    .map(str::to_owned)
                            }),
                    );
                }
            }
        }
        Ok(subject)
    }
}
