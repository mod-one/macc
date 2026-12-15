//! One proposal-only diagnosis per unresolved intervention revision. Keep the
//! original operator exchange immutable and never put a decision back to pending.
use super::*;

impl SupervisedResponse {
    pub(crate) fn check_diagnosis(&self) -> bool {
        self.original.status == "blocked_external"
    }
}

impl Store {
    pub(crate) fn request_check_diagnosis(&mut self, decision: &Decision) -> crate::Result<()> {
        let _lock = self.mutation_lock()?;
        let d = self.decision(&decision.id)?;
        if d.status != "blocked_external" || d != *decision {
            return Ok(());
        }
        let Some(intervention) = &d.request.intervention else {
            return Ok(());
        };
        let p = policy(&self.root)?;
        self.check_observable_intervention(&d, &intervention.expected_result)?;
        self.verify_human_binding(&d, &p)?;
        let tx = sql(self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
        // INSERT OR IGNORE also bounds retries across daemon restarts.
        enqueue(&tx, &d, &p, false)?;
        sql(tx.commit())
    }

    pub(super) fn finish_check_diagnosis(
        &mut self,
        job: &mut SupervisedResponse,
        proposal: &SupervisorResponseProposal,
    ) -> crate::Result<()> {
        use SupervisorResponseAction::*;
        if !matches!(
            proposal.action,
            ProposeResumeCheck | KeepBlocked | ReclassifyBlocker
        ) || proposal.clarification.is_some()
        {
            return Err(error(
                "A check diagnosis may only propose a verifier or retain the wait",
            ));
        }
        let payload = self.supervisor_payload(job)?;
        let current =
            digest(&json!({"response":job.original,"policy":job.policy_digest,"payload":payload}));
        if current != proposal.acknowledgement {
            return Err(error("Retained work changed during check diagnosis"));
        }
        proposals::validate_proposal(self, &self.plan(&job.plan_id)?, &job.original, proposal)?;
        job.status = "no_change".into();
        job.detail = if proposal.verification.is_some() {
            "Verifier proposed. Awaiting native observation of the retained condition"
        } else {
            "Diagnosis completed. External action is still required"
        }
        .into();
        self.save_supervised_response(job)
    }
}
