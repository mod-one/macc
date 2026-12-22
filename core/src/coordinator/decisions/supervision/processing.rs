use super::*;

impl Store {
    /// A rejected model never generated a proposal. Refund just that invocation
    /// after the supervisor has verified its replacement and the failure receipt.
    pub fn requeue_model_rejection(
        &mut self,
        expected: &SupervisedResponse,
    ) -> crate::Result<bool> {
        let _lock = self.mutation_lock()?;
        let mut job = self.supervised_response(&expected.id)?;
        if &job != expected
            || job.status != "failed"
            || job.owner.is_some()
            || job.attempts == 0
            || job.acknowledged_at.is_some()
            || job.proposal.is_some()
            || job.applied_at.is_some()
            || job.configuration_applied
            || !job.resume.is_empty()
        {
            return Ok(false);
        }
        if let Err(e) = self.check_supervised_revision(&job) {
            self.retire_supervisor_proposal(&mut job, &e.to_string())?;
            return Ok(false);
        }
        job.status = "queued".into();
        job.detail = "Model corrected. Operator response queued for a fresh proposal.".into();
        job.attempts -= 1;
        job.delivered_at = None;
        job.prompt_digest = None;
        job.context_digest = None;
        job.lease_until = 0;
        self.save_supervised_response(&job)?;
        Ok(true)
    }

    pub fn claim_supervisor_response(
        &mut self,
        owner: &str,
    ) -> crate::Result<Option<SupervisorResponseContext>> {
        if owner.trim().is_empty() {
            return Err(error("A supervisor owner is required"));
        }
        let p = policy(&self.root)?;
        if !p.enabled {
            return Ok(None);
        }
        self.refresh_project_instructions()?;
        let _lock = self.mutation_lock()?;
        let now_unix = chrono::Utc::now().timestamp();
        for mut job in self.supervisor_responses()? {
            if !matches!(job.status.as_str(), "queued" | "processing") {
                continue;
            }
            if let Err(e) = self.check_supervised_revision(&job) {
                self.retire_supervisor_proposal(&mut job, &e.to_string())?;
                continue;
            }
            if job.status == "processing" && !supervisor_response_reclaimable(&job, now_unix) {
                continue;
            }
            let interrupted = (job.status == "processing" && job.lease_until >= now_unix)
                .then(|| job.owner.clone().unwrap_or_default());
            if job.attempts >= p.investigation.max_rounds {
                job.status = "failed".into();
                job.detail = "Supervisor response budget exhausted; revise the response or explicitly retry after inspecting the retained report".into();
                job.owner = None;
                self.save_supervised_response(&job)?;
                continue;
            }
            let payload = match self.supervisor_payload(&job) {
                Ok(payload) => payload,
                Err(e) => {
                    job.status = "failed".into();
                    job.detail = e.to_string();
                    self.save_supervised_response(&job)?;
                    continue;
                }
            };
            let context_digest = digest(
                &json!({"response":job.original,"policy":job.policy_digest,"payload":payload}),
            );
            let config = crate::load_canonical_config(
                &crate::ProjectPaths::from_root(&self.root).config_path,
            )?;
            job.attempts += 1;
            job.status = "processing".into();
            job.owner = Some(owner.into());
            job.lease_until = now_unix
                .saturating_add(
                    config
                        .automation
                        .supervisor
                        .unwrap_or_default()
                        .intervention_timeout_seconds as i64,
                )
                .saturating_add(120);
            job.context_digest = Some(context_digest.clone());
            job.detail = match &interrupted {
                // Its previous owner exited before finishing: requeued now
                // instead of waiting for the lease to expire.
                Some(previous) => format!("Previous attempt interrupted: supervisor {previous} exited before finishing; reclaimed and requeued. Supervisor is preparing effects; no worker retry or prerequisite verification has been authorized"),
                None => "Supervisor is preparing effects; no worker retry or prerequisite verification has been authorized".into(),
            };
            if let Some(previous) = &interrupted {
                tracing::warn!(response = %job.id, previous = %previous, "Supervisor response reclaimed from an exited owner");
            }
            let context = SupervisorResponseContext {
                job: job.clone(),
                digest: context_digest,
                payload,
            };
            if serde_json::to_vec(&context)
                .map_err(|e| error(e.to_string()))?
                .len()
                > p.max_context_bytes
            {
                job.status = "failed".into();
                job.owner = None;
                job.detail = "Supervisor response context exceeds the configured byte budget; original message and evidence were retained without truncation".into();
                self.save_supervised_response(&job)?;
                continue;
            }
            self.save_supervised_response(&job)?;
            return Ok(Some(context));
        }
        Ok(None)
    }

    pub(super) fn supervisor_payload(&self, job: &SupervisedResponse) -> crate::Result<Value> {
        let plan = self.plan(&job.plan_id)?;
        if self.projection_diff(&self.root, &plan)?["changed"] == true {
            return Err(error("The PRD changed outside its versioned plan; reconcile its source before processing this response"));
        }
        let subject = self.supervisor_response_subject(job)?;
        let project_directive = self
            .project_instruction_ancestry(job)?
            .map(|lineage| lineage.directive);
        let registry = if project_directive.is_some() {
            crate::prd_queue::plan_registry::for_graph(&self.root, &plan, &Default::default())?
        } else {
            registry_for_plan(&self.root, &plan)?
        };
        let task = &subject.request.task_id;
        let tasks = super::super::graph::tasks(&plan.graph)?;
        let mut wanted = std::collections::BTreeSet::new();
        wanted.insert(task.as_str());
        wanted.extend(
            job.original
                .request
                .affected_tasks
                .iter()
                .map(String::as_str),
        );
        // Replanning a gate requires its downstream contracts as well as its
        // prerequisites; otherwise the supervisor cannot preserve real blockers.
        for node in tasks {
            if let Some(id) = node["id"].as_str() {
                if self.decision_applies(&plan, &subject, id)? {
                    wanted.insert(id);
                }
            }
        }
        loop {
            let count = wanted.len();
            for node in tasks {
                if node["id"].as_str().is_some_and(|id| wanted.contains(id)) {
                    wanted.extend(
                        node["dependencies"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str),
                    );
                }
            }
            if wanted.len() == count {
                break;
            }
        }
        let contracts = tasks
            .iter()
            .filter(|n| n["id"].as_str().is_some_and(|id| wanted.contains(id)))
            .map(super::super::graph::contract)
            .collect::<Vec<_>>();
        let mut evidence = Vec::new();
        let resolution_artifacts = job
            .original
            .resolution
            .as_ref()
            .map(|r| r.artifacts.as_slice())
            .unwrap_or_default();
        for reference in job
            .original
            .request
            .artifacts
            .iter()
            .chain(resolution_artifacts)
        {
            if self.can_deliver_evidence(&reference.id)? {
                evidence.push(self.artifact(&reference.id)?);
            }
        }
        let config =
            crate::load_canonical_config(&crate::ProjectPaths::from_root(&self.root).config_path)?;
        // Old unblock commands kept their exact text only in native events. Attach
        // evidence only when the task has an unambiguous registered plan identity.
        let unique_task_plan = self
            .plans()?
            .iter()
            .filter(|p| {
                p.graph["tasks"]
                    .as_array()
                    .is_some_and(|ts| ts.iter().any(|t| t["id"] == *task))
            })
            .count()
            == 1;
        let legacy_unblocks = if job.legacy && unique_task_plan {
            crate::coordinator_storage::CoordinatorReader::for_project(
                &crate::ProjectPaths::from_root(&self.root),
            )?
            .recent_events(256)?
            .into_iter()
            .rev()
            .filter(|e| {
                e.task_id.as_deref() == Some(task.as_str()) && e.event_type == "task_unblocked"
            })
            .take(4)
            .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        Ok(json!({
            "purpose":if job.check_diagnosis() {"resume_check_diagnosis"} else {"supervisor_response_reconciliation"}, "project":self.root,
            "project_instruction":project_directive.as_ref().map(|directive| json!({
                "id":directive.id,"version":directive.version,"project_id":directive.project_id,
                "source_decision_id":directive.original.id,"original_digest":digest(&directive.original),
                "scope":"current_project_only","instruction":"Apply this directive to this plan only; other queued PRDs have separate jobs. Preserve the exact original response from the job."
            })),"instruction_scope":if project_directive.is_some() { "project" } else { "task" },
            "plan_id":plan.id,"graph_version":plan.graph_version,"source":plan.source,"reference_branch":plan.reference_branch,
            "contracts":contracts,"retained_work":registry.find_task(task),
            "configuration_revision":crate::config::transaction::revision(&config)?,
            "enabled_tools":config.tools.enabled,"policy":policy(&self.root)?,"released_evidence":evidence,
            "legacy_unblock_evidence":legacy_unblocks,
            "legacy_evidence_notice":"Historical operator evidence, not a new vote, action result or authorization. Missing or ambiguous provenance cannot authorize effects.",
            "constraints":["Keep the original message exact and separate from your interpretation", "Do not edit source, configuration, PRDs or runtime state; return a native effects proposal", "A deferred test is unverified, never passed; retain exact criteria as named verification tasks", "Current development environment does not redefine the supported product environment", "Only the native policy can authorize effects; a free message is not an approval", "Independent work must continue; do not broaden the blocked scope"]
        }))
    }
}
