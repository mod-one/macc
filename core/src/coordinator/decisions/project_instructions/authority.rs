use super::*;

impl Store {
    /// Withdrawal reduces authority, so it remains possible after queue removal
    /// or policy changes. This predicate grants no answer, revise or apply scope.
    pub fn is_project_instruction_root(&self, id: &str) -> crate::Result<bool> {
        let current = self.decision(id)?;
        Ok(self.instruction_records()?.iter().any(|d| {
            d.project_id == self.project_id
                && d.original.id == current.id
                && d.original.plan_id == current.plan_id
        }))
    }

    pub(super) fn validate_project_instruction(&self, d: &ProjectInstruction) -> crate::Result<()> {
        let current = self.decision(&d.original.id)?;
        let p = policy(&self.root)?;
        let resolved = current.version == d.original.version + 1 && current.status == "resolved";
        if d.project_id != self.project_id
            || !p.enabled
            || digest(&p) != d.policy_digest
            || current.resolution != d.original.resolution
            || !(current.version == d.original.version && current.status == "awaiting_supervisor"
                || resolved)
            || current
                .resolution
                .as_ref()
                .is_none_or(|r| r.instruction_scope != InstructionScope::Project)
            || current.request.expires_at.as_ref().is_some_and(|at| {
                chrono::DateTime::parse_from_rfc3339(at)
                    .is_ok_and(|at| at.timestamp() <= chrono::Utc::now().timestamp())
            })
        {
            return Err(error("Project instruction revoked, expired, superseded or its policy changed; pending effects are not authorized"));
        }
        self.verify_human_binding(&current, &p)
    }

    pub(in crate::coordinator::decisions) fn check_project_instruction_response(
        &self,
        job: &SupervisedResponse,
    ) -> crate::Result<bool> {
        let Some(d) = self.project_instruction_for_response(job)? else {
            return Ok(false);
        };
        self.validate_project_instruction(&d)?;
        let plan = self.plan(&job.plan_id)?;
        if job.original != d.original
            || job.decision_id != d.original.id
            || job.answer_version != d.version
            || job.policy_digest != d.policy_digest
            || plan.project_id != d.project_id
            || plan.reference_branch != d.reference_branch
            || !self.project_instruction_plan_configured(&plan)?
        {
            return Err(error(
                "Project instruction response provenance or plan scope changed",
            ));
        }
        Ok(true)
    }

    /// Scope the mandate for validation without modifying the original message or its attestation.
    pub(in crate::coordinator::decisions) fn supervisor_response_subject(
        &self,
        job: &SupervisedResponse,
    ) -> crate::Result<Decision> {
        if !self.check_project_instruction_response(job)? {
            self.project_instruction_ancestry(job)?;
            return Ok(job.original.clone());
        }
        let plan = self.plan(&job.plan_id)?;
        let mut subject = job.original.clone();
        subject.plan_id = plan.id.clone();
        if plan.id != job.original.plan_id {
            // A request to reconcile another plan is not a request to attest that
            // the original plan's physical intervention or approval happened.
            subject.request.kind = "decision".into();
            subject.request.intervention = None;
        }
        // A directive is project-wide, but each consequence stays in its own plan.
        subject.request.scope = "task".into();
        subject.request.task_id = super::super::graph::tasks(&plan.graph)?
            .first()
            .and_then(|task| task["id"].as_str())
            .ok_or_else(|| error("Project instruction plan has no tasks"))?
            .into();
        subject.request.affected_tasks = super::super::graph::tasks(&plan.graph)?
            .iter()
            .filter_map(|task| task["id"].as_str().map(str::to_owned))
            .collect();
        // Original paths describe the original question, not the explicitly expanded mandate.
        // Each task's path boundary and every native gate still apply during patch validation.
        subject.request.affected_paths.clear();
        subject.request.requirement_refs.clear();
        subject.request.supersedes.clear();
        subject.reused_from = None;
        Ok(subject)
    }

    /// Permit only linked native proposals in configured queued plans, not arbitrary future decisions.
    pub fn is_project_instruction_decision(&self, id: &str) -> crate::Result<bool> {
        let decision = self.decision(id)?;
        if self
            .project_instructions()?
            .iter()
            .any(|d| d.original.id == id && d.status == "active")
        {
            return self.project_instruction_plan_configured(&self.plan(&decision.plan_id)?);
        }
        if decision.requester_origin != "supervisor_reconciliation" {
            return Ok(false);
        }
        let Some(response_id) = decision
            .request
            .topic
            .as_deref()
            .and_then(|topic| topic.strip_prefix("supervisor-response:"))
        else {
            return Ok(false);
        };
        let Some(job) = self.supervisor_responses()?.into_iter().find(|job| {
            job.id == response_id
                && job.plan_id == decision.plan_id
                && job.proposal_decision_id.as_deref() == Some(id)
        }) else {
            return Ok(false);
        };
        if self.project_instruction_ancestry(&job)?.is_none() {
            return Ok(false);
        }
        self.project_instruction_plan_configured(&self.plan(&job.plan_id)?)
    }

    pub(super) fn project_instruction_plan_configured(&self, plan: &Plan) -> crate::Result<bool> {
        let config =
            crate::load_canonical_config(&crate::ProjectPaths::from_root(&self.root).config_path)?;
        let cfg = crate::config::CoordinatorConfigResolved::resolve(
            config.automation.coordinator.as_ref(),
        );
        if plan.project_id != self.project_id || plan.reference_branch != cfg.reference_branch {
            return Ok(false);
        }
        let sources = config
            .automation
            .coordinator
            .as_ref()
            .map(|c| c.prd_files.clone())
            .unwrap_or_default();
        let sources = if sources.is_empty() {
            vec![cfg.prd_file.unwrap_or_else(|| "prd.json".into())]
        } else {
            sources
        };
        let expected = super::super::graph::projection_path(&self.root, &plan.source)?;
        for source in sources {
            if super::super::graph::projection_path(&self.root, &source)? == expected {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(in crate::coordinator::decisions) fn finish_project_instruction_response(
        &mut self,
        job: &mut SupervisedResponse,
        status: &str,
        outcome: &str,
    ) -> crate::Result<bool> {
        if !self.check_project_instruction_response(job)? {
            return Ok(false);
        }
        job.status = outcome.into();
        job.applied_at = (outcome == "applied").then(now);
        job.owner = None;
        job.detail = if status == "blocked_external" { "Supervisor retained a blocker in this plan. No effects were applied; the project instruction is not fully reconciled and needs operator attention." } else if outcome == "applied" { "This plan's authorized effects are published. Other PRDs have independent reconciliation results; verification remains unverified." } else { "This plan requires no authorized changes. The original directive remains active for future PRDs." }.into();
        let tx = sql(self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
        sql(tx.execute(
            "UPDATE metadata SET value=?2 WHERE key=?1",
            rusqlite::params![format!("supervisor-response:{}", job.id), encode(job)?],
        ))?;
        event(&tx, &job.plan_id, "supervisor.response", job)?;
        sql(tx.commit())?;
        if let Some(mut item) = self
            .project_instruction_plans()?
            .into_iter()
            .find(|r| r.response_id.as_deref() == Some(&job.id))
        {
            item.graph_digest = digest(&self.plan(&job.plan_id)?.graph);
            if status == "blocked_external" {
                item.status = "error".into();
                item.detail = job.detail.clone();
            }
            self.save_instruction_plan(&item)?;
        }
        self.finish_project_instruction_if_ready(&job.decision_id)?;
        Ok(true)
    }

    pub(super) fn finish_project_instruction_if_ready(
        &mut self,
        decision_id: &str,
    ) -> crate::Result<()> {
        let Some(d) = self
            .instruction_records()?
            .into_iter()
            .find(|d| d.original.id == decision_id && self.validate_project_instruction(d).is_ok())
        else {
            return Ok(());
        };
        let records = self.project_instruction_plans()?;
        let records: Vec<_> = records
            .iter()
            .filter(|r| r.directive_id == d.id && r.directive_version == d.version)
            .collect();
        if records.is_empty()
            || records
                .iter()
                .any(|r| !matches!(r.status.as_str(), "applied" | "no_change"))
        {
            return Ok(());
        }
        let mut decision = self.decision(decision_id)?;
        if decision.status != "awaiting_supervisor"
            || matches!(decision.request.kind.as_str(), "approval" | "authorization")
        {
            return Ok(());
        }
        decision.version += 1;
        decision.status = "resolved".into();
        let mut plan = self.plan(&decision.plan_id)?;
        plan.decision_epoch += 1;
        let tx = sql(self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
        sql(tx.execute(
            "UPDATE requests SET payload=?2 WHERE id=?1",
            rusqlite::params![decision.id, encode(&decision)?],
        ))?;
        save_plan(&tx, &plan)?;
        event(
            &tx,
            &plan.id,
            "decision.lifecycle",
            &json!({"action":"project_instruction_reconciled","directive_id":d.id,"version":d.version,"decision":decision}),
        )?;
        event(
            &tx,
            &plan.id,
            "project.instruction.reconciled",
            &json!({"directive_id":d.id,"version":d.version,"decision":decision}),
        )?;
        sql(tx.commit())
    }
}
