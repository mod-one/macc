use super::super::graph;
use super::*;
use crate::config::transaction;
#[cfg(test)]
use crate::config::CanonicalConfig;

mod configuration;
mod continuations;
mod request;
mod retirement;
mod validation;

use configuration::configured;
use request::proposal_request;
pub(super) use validation::validate_proposal;

#[derive(Serialize, Deserialize)]
struct ApplicationReceipt {
    request_digest: String,
    version: u64,
    target_config_revision: Option<String>,
}

impl Store {
    /// Call from native submit/answer before committing a supervisor child effect.
    pub(crate) fn guard_supervisor_response_effects(
        &self,
        request: &Request,
        patch: Option<&Patch>,
    ) -> crate::Result<()> {
        let Some(id) = request
            .topic
            .as_deref()
            .and_then(|topic| topic.strip_prefix(PREFIX))
        else {
            return Ok(());
        };
        let job = self.supervised_response(id)?;
        self.check_supervised_revision(&job)?;
        let proposal = job
            .proposal
            .as_ref()
            .ok_or_else(|| error("Missing supervisor proposal"))?;
        self.validate_supervisor_lineage(&job, proposal)?;
        if !matches!(job.status.as_str(), "awaiting_approval" | "applying")
            || request != &proposal_request(self, &job, proposal)?
            || patch != proposal.patch.as_ref()
        {
            return Err(error(
                "Only the exact current supervisor proposal can be approved",
            ));
        }
        let payload = self.supervisor_payload(&job)?;
        let current =
            digest(&json!({"response":job.original,"policy":job.policy_digest,"payload":payload}));
        if job.context_digest.as_deref() != Some(current.as_str()) {
            return Err(error(
                "Supervisor context changed; reprocess the response before applying effects",
            ));
        }
        Ok(())
    }

    pub fn complete_supervisor_response(
        &mut self,
        id: &str,
        owner: &str,
        proposal: &SupervisorResponseProposal,
    ) -> crate::Result<()> {
        {
            let _lock = self.mutation_lock()?;
            let mut job = self.owned_supervised_response(id, owner)?;
            if job.delivered_at.is_none()
                || job.prompt_digest.as_ref().is_none_or(|s| s.is_empty())
                || job.context_digest.as_deref() != Some(proposal.acknowledgement.as_str())
                || proposal.acknowledgement.is_empty()
            {
                return Err(error(
                    "Supervisor must acknowledge the exact delivered response context",
                ));
            }
            // Retain the diagnosis even when its proposed consequences cannot be accepted.
            job.acknowledged_at = Some(now());
            job.interpretation = proposal.interpretation.clone();
            job.proposal = Some(proposal.clone());
            job.owner = None;
            if job.check_diagnosis() {
                self.finish_check_diagnosis(&mut job, proposal)?;
                drop(_lock);
                return crate::coordinator::resume_check::request_replay(
                    &crate::ProjectPaths::from_root(&self.root),
                );
            }
            job.status = "awaiting_approval".into();
            job.detail = "Response acknowledged; proposed effects are not yet applied".into();
            self.save_supervised_response(&job)?;
        }
        self.reconcile_supervisor_responses()
    }

    pub fn reconcile_supervisor_responses(&mut self) -> crate::Result<()> {
        let _lock = self.mutation_lock()?;
        for mut job in self.supervisor_responses()? {
            if matches!(job.status.as_str(), "applied" | "no_change") {
                continue;
            }
            if job.status == "superseded" {
                let reason = job.detail.clone();
                self.retire_supervisor_proposal(&mut job, &reason)?;
                continue;
            }
            if let Err(e) = self.check_supervised_revision(&job) {
                self.retire_supervisor_proposal(&mut job, &e.to_string())?;
                continue;
            }
            if !matches!(job.status.as_str(), "awaiting_approval" | "applying") {
                continue;
            }
            if let Err(e) = self.reconcile_supervised_proposal(&mut job) {
                // A committed graph/configuration is not rolled back or reported as applied.
                if job.status != "applying" {
                    job.status = "failed".into();
                }
                job.detail = e.to_string();
                self.save_supervised_response(&job)?;
            }
        }
        Ok(())
    }

    fn reconcile_supervised_proposal(&mut self, job: &mut SupervisedResponse) -> crate::Result<()> {
        let proposal = job
            .proposal
            .clone()
            .ok_or_else(|| error("Missing supervisor proposal"))?;
        let mut plan = self.plan(&job.plan_id)?;
        let policy = policy(&self.root)?;
        if !policy.enabled {
            return Err(error("Decision policy disabled; effects remain pending"));
        }
        let key = format!("supervisor-application:{}", job.id);
        let request = proposal_request(self, job, &proposal)?;
        let recovered = self
            .decisions(&plan.id)?
            .into_iter()
            .find(|d| d.request.idempotency_key == request.idempotency_key);
        let child = if let Some(id) = &job.proposal_decision_id {
            self.decision(id)?
        } else if let Some(child) = recovered {
            // submit_locked committed before its caller could persist the child link.
            job.proposal_decision_id = Some(child.id.clone());
            self.save_supervised_response(job)?;
            child
        } else {
            validate_proposal(
                self,
                &plan,
                &self.supervisor_response_subject(job)?,
                &proposal,
            )?;
            self.guard_supervisor_response_effects(&request, proposal.patch.as_ref())?;
            let target = proposal.configuration.as_ref().map(|effect| {
                let config = crate::load_canonical_config(&crate::ProjectPaths::from_root(&self.root).config_path)?;
                if transaction::revision(&config)? != effect.expected_revision {
                    return Err(error("Configuration changed before proposal approval; prepare a new proposal"));
                }
                transaction::revision(&configured(config, effect)?)
            }).transpose()?;
            if proposal.action.retains_block() {
                return self.finish_supervised_proposal(job, "blocked_external", "no_change");
            }
            let receipt = ApplicationReceipt {
                request_digest: digest(&request),
                version: 1,
                target_config_revision: target,
            };
            let tx = sql(self
                .db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
            let inserted = sql(tx.execute(
                "INSERT OR IGNORE INTO metadata(key,value) VALUES(?1,?2)",
                rusqlite::params![key, encode(&receipt)?],
            ))?;
            if inserted != 0 {
                event(
                    &tx,
                    &job.plan_id,
                    "supervisor.application",
                    &json!({"id":job.id,"plan_id":job.plan_id,"receipt":receipt}),
                )?;
            }
            sql(tx.commit())?;
            // The caller holds the mutation fence. Do not call submit(), which locks again.
            let child = self.submit_locked(
                &plan,
                request,
                "supervisor reconciliation",
                "supervisor_reconciliation",
                &policy,
                None,
                None,
            )?;
            job.proposal_decision_id = Some(child.id.clone());
            self.save_supervised_response(job)?;
            child
        };
        plan = self.plan(&job.plan_id)?;
        let receipt: ApplicationReceipt = decode(&sql(self.db.query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [&key],
            |r| r.get::<_, String>(0),
        ))?)?;
        let custom_continuation = self.has_supervisor_custom_continuation(job, &child)?;
        if digest(&child.request) != receipt.request_digest
            || digest(&proposal_request(self, job, &proposal)?) != receipt.request_digest
            || child.requester_origin != "supervisor_reconciliation"
            || child.plan_id != job.plan_id
            || child.request.topic.as_deref() != Some(format!("{PREFIX}{}", job.id).as_str())
            || child.version < receipt.version
            || proposal.action != SupervisorResponseAction::Clarify
                && !custom_continuation
                && child.version > receipt.version + 1
            || matches!(
                child.status.as_str(),
                "revoked" | "superseded" | "expired" | "rejected"
            )
            || proposal.action != SupervisorResponseAction::Clarify
                && !custom_continuation
                && child.status == "awaiting_supervisor"
        {
            job.status = "failed".into();
            return Err(error(
                "Proposal decision changed or was withdrawn; original response remains pending",
            ));
        }
        if proposal.action == SupervisorResponseAction::Clarify || custom_continuation {
            return self.reconcile_supervisor_clarification(job, child, &policy);
        }
        let authorized = child.status == "resolved"
            && child.resolution.as_ref().is_some_and(|r| {
                !r.advisory
                    && r.conditions.is_empty()
                    && r.selected_option_id.as_deref() == Some("apply")
                    && matches!(r.outcome.as_str(), "" | "answer")
                    && r.policy_digest == job.policy_digest
                    && if r.origin.starts_with("human") {
                        r.response_mode == Some(AnswerMode::Structured)
                            && r.answered_version == Some(receipt.version)
                            && (proposal.patch.is_none() || r.patch_applied)
                    } else {
                        r.origin == "delegated_autonomous" && child.version == receipt.version
                    }
            });
        if !authorized {
            job.detail = "Waiting for explicit approval of the exact proposal; no effects are authorized by the original free text".into();
            return self.save_supervised_response(job);
        }
        self.verify_human_binding(&child, &policy)?;
        if proposal.patch.is_none() && proposal.configuration.is_none() {
            self.guard_supervisor_response_effects(&child.request, None)?;
            return self.finish_supervised_proposal(job, "resolved", "no_change");
        }
        if child.request.patch_for(Some("apply")) != proposal.patch.as_ref() {
            return Err(error(
                "Approved patch does not match the recorded supervisor proposal",
            ));
        }
        if let Some(patch) = &proposal.patch {
            let committed: Option<String> = sql(self
                .db
                .query_row(
                    "SELECT payload FROM operations WHERE plan_id=?1 AND key=?2",
                    rusqlite::params![plan.id, patch.idempotency_key],
                    |r| r.get(0),
                )
                .optional())?;
            let committed: Value =
                decode(&committed.ok_or_else(|| error("Approved graph has not been committed"))?)?;
            if committed["fingerprint"] != digest(patch)
                || committed["version"].as_u64() != Some(plan.graph_version)
            {
                return Err(error("Graph changed after proposal approval; reconcile before applying remaining effects"));
            }
        } else if digest(&graph::contract(graph::task(
            &plan.graph,
            &child.request.task_id,
        )?)) != child.subject_digest
        {
            return Err(error(
                "Proposal subject changed before applying its effects",
            ));
        }
        job.status = "applying".into();
        job.detail =
            "Approved effects are being projected; the original request remains pending".into();
        self.save_supervised_response(job)?;
        let root = self.root.clone();
        self.project_selected(&root, Some(&plan.id))?;
        plan = self.plan(&plan.id)?;
        if plan.projected_version != plan.graph_version
            || self.projection_diff(&root, &plan)?["changed"] == true
        {
            return Err(error(
                "Plan effects are not projected yet; original request remains pending",
            ));
        }
        if let Some(effect) = &proposal.configuration {
            let target = receipt
                .target_config_revision
                .as_deref()
                .ok_or_else(|| error("Missing configuration application receipt"))?;
            let paths = crate::ProjectPaths::from_root(&root);
            // CAS happens inside the canonical transaction, including recovery after a crash
            // between its atomic write and the durable configuration_applied receipt.
            transaction::update(&paths, None, |config| {
                let revision = transaction::revision(config)?;
                if revision == target {
                    return Ok(());
                }
                if revision != effect.expected_revision {
                    return Err(crate::MaccError::ConfigRevisionConflict);
                }
                let next = configured(config.clone(), effect)?;
                if transaction::revision(&next)? != target {
                    return Err(error("Configuration proposal changed"));
                }
                *config = next;
                Ok(())
            })?;
            job.configuration_applied = true;
            self.save_supervised_response(job)?;
        }
        self.check_supervised_revision(job)?;
        self.finish_supervised_proposal(job, "resolved", "applied")
    }

    fn finish_supervised_proposal(
        &mut self,
        job: &mut SupervisedResponse,
        status: &str,
        outcome: &str,
    ) -> crate::Result<()> {
        self.check_supervised_revision(job)?;
        let mut decision = self.decision(&job.decision_id)?;
        if status == "resolved"
            && matches!(decision.request.kind.as_str(), "approval" | "authorization")
        {
            return Err(error(
                "Supervisor effects cannot resolve approval or authorization",
            ));
        }
        if status == "resolved" {
            job.resume = resume::targets(self, &self.plan(&job.plan_id)?, job)?;
        }
        if self.finish_project_instruction_response(job, status, outcome)? {
            return Ok(());
        }
        let mut plan = self.plan(&job.plan_id)?;
        decision.version += 1;
        decision.status = status.into();
        plan.decision_epoch += 1;
        job.status = outcome.into();
        job.applied_at = (outcome == "applied").then(now);
        job.detail = if outcome == "applied" {
            "Authorized effects are committed and projected; deferred checks remain unverified"
        } else if status == "resolved" {
            "Context acknowledged and retained; no plan, configuration or verification result changed"
        } else {
            "Supervisor retained the blocker; no evidence or approval was fabricated"
        }
        .into();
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
            &json!({"action":"supervisor_response_reconciled","response_id":job.id,"decision":decision}),
        )?;
        persist_job(&tx, job)?;
        sql(tx.commit())
    }

    fn validate_supervisor_lineage(
        &self,
        job: &SupervisedResponse,
        proposal: &SupervisorResponseProposal,
    ) -> crate::Result<()> {
        let plan = self.plan(&job.plan_id)?;
        let mut current = job.clone();
        let mut seen = std::collections::BTreeSet::new();
        loop {
            if !seen.insert(current.id.clone()) {
                return Err(error("Supervisor response lineage contains a cycle"));
            }
            self.check_supervised_revision(&current)?;
            validate_proposal(
                self,
                &plan,
                &self.supervisor_response_subject(&current)?,
                proposal,
            )?;
            let Some(id) = current
                .original
                .request
                .topic
                .as_deref()
                .and_then(|topic| topic.strip_prefix(PREFIX))
            else {
                break;
            };
            let parent = self.supervised_response(id)?;
            if parent.plan_id != job.plan_id
                || parent.proposal_decision_id.as_deref() != Some(&current.decision_id)
            {
                return Err(error("Clarification is not bound to its original response"));
            }
            current = parent;
        }
        if proposal.action == SupervisorResponseAction::Clarify
            && seen.len() > policy(&self.root)?.investigation.max_rounds as usize
        {
            return Err(error("Supervisor clarification budget exhausted; keep the task blocked and revise its scope explicitly"));
        }
        Ok(())
    }

    fn reconcile_supervisor_clarification(
        &mut self,
        job: &mut SupervisedResponse,
        mut child: Decision,
        policy: &Policy,
    ) -> crate::Result<()> {
        self.verify_human_binding(&child, policy)?;
        let continued = self
            .supervisor_responses()?
            .into_iter()
            .rev()
            .find(|r| r.decision_id == child.id && r.original.resolution == child.resolution);
        if let Some(continued) = continued {
            if continued.policy_digest != job.policy_digest {
                return Err(error("Clarification policy changed"));
            }
            if matches!(continued.status.as_str(), "applied" | "no_change")
                && child.version == continued.answer_version + 1
            {
                let blocked = child.status == "blocked_external";
                return self.finish_supervised_proposal(
                    job,
                    if blocked {
                        "blocked_external"
                    } else {
                        "resolved"
                    },
                    if blocked {
                        "no_change"
                    } else {
                        &continued.status
                    },
                );
            }
            job.detail = format!("Clarification recorded; supervisor response {} is {}. The reply grants no effects by itself.", continued.id, continued.status);
        } else if child.resolution.is_some() && child.status == "resolved" {
            // Even a structured clarification reply needs interpretation, not automatic effects.
            child.version += 1;
            child.status = "awaiting_supervisor".into();
            let mut plan = self.plan(&job.plan_id)?;
            plan.decision_epoch += 1;
            let tx = sql(self
                .db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
            sql(tx.execute(
                "UPDATE requests SET payload=?2 WHERE id=?1",
                rusqlite::params![child.id, encode(&child)?],
            ))?;
            save_plan(&tx, &plan)?;
            event(
                &tx,
                &plan.id,
                "decision.lifecycle",
                &json!({"action":"clarification_response_queued","source_response":job.id,"decision":child}),
            )?;
            enqueue(&tx, &child, policy, false)?;
            sql(tx.commit())?;
            job.detail = "Clarification recorded; waiting for supervisor reconciliation, not permission to resume".into();
        } else {
            job.detail = format!(
                "Clarification {} requires a response; no prerequisite was marked satisfied",
                child.id
            );
        }
        self.save_supervised_response(job)
    }
}

fn persist_job(tx: &Transaction<'_>, job: &SupervisedResponse) -> crate::Result<()> {
    sql(tx.execute(
        "UPDATE metadata SET value=?2 WHERE key=?1",
        rusqlite::params![format!("{PREFIX}{}", job.id), encode(job)?],
    ))?;
    event(tx, &job.plan_id, "supervisor.response", job)
}

#[cfg(test)]
#[path = "proposals_tests.rs"]
mod tests;
