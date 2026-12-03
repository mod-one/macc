//! Retire obsolete native proposals without rolling back committed effects.
use super::*;

impl Store {
    pub(in crate::coordinator::decisions::supervision) fn retire_supervisor_proposal(
        &mut self,
        job: &mut SupervisedResponse,
        reason: &str,
    ) -> crate::Result<()> {
        let before = job.clone();
        let mut plan = self.plan(&job.plan_id)?;
        let topic = format!("{PREFIX}{}", job.id);
        let children = self.decisions(&job.plan_id)?;
        let tx = sql(self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
        let mut changed = false;
        let mut retained = job.configuration_applied;
        if job
            .proposal
            .as_ref()
            .is_some_and(|p| p.configuration.is_some())
            && !retained
        {
            let receipt: Option<String> = sql(tx
                .query_row(
                    "SELECT value FROM metadata WHERE key=?1",
                    [format!("supervisor-application:{}", job.id)],
                    |r| r.get(0),
                )
                .optional())?;
            if let Some(target) = receipt
                .map(|s| decode::<ApplicationReceipt>(&s))
                .transpose()?
                .and_then(|r| r.target_config_revision)
            {
                let config = crate::load_canonical_config(
                    &crate::ProjectPaths::from_root(&self.root).config_path,
                )?;
                retained = transaction::revision(&config)? == target;
            }
        }
        for mut child in children.into_iter().filter(|d| {
            d.requester_origin == "supervisor_reconciliation"
                && d.request.topic.as_deref() == Some(topic.as_str())
                && d.request.idempotency_key == topic
        }) {
            if matches!(
                child.status.as_str(),
                "superseded" | "withdrawn" | "revoked"
            ) {
                continue;
            }
            let committed =
                if let Some(patch) = job.proposal.as_ref().and_then(|p| p.patch.as_ref()) {
                    let value: Option<String> = sql(tx
                        .query_row(
                            "SELECT payload FROM operations WHERE plan_id=?1 AND key=?2",
                            rusqlite::params![job.plan_id, patch.idempotency_key],
                            |r| r.get(0),
                        )
                        .optional())?;
                    value
                        .map(|s| decode::<Value>(&s))
                        .transpose()?
                        .is_some_and(|v| v["fingerprint"] == digest(patch))
                } else {
                    false
                };
            if committed || retained {
                retained = true;
                continue;
            }
            child.version += 1;
            child.status = "superseded".into();
            sql(tx.execute(
                "UPDATE requests SET payload=?2 WHERE id=?1",
                rusqlite::params![child.id, encode(&child)?],
            ))?;
            event(
                &tx,
                &job.plan_id,
                "decision.lifecycle",
                &json!({
                    "action":"supervisor_proposal_superseded", "actor":"MACC supervisor reconciliation",
                    "response_id":job.id, "reason":reason, "decision":child
                }),
            )?;
            plan.decision_epoch += 1;
            changed = true;
        }
        job.status = "superseded".into();
        job.owner = None;
        job.lease_until = 0;
        job.detail = reason.into();
        const RETAINED: &str = "Committed effects and their authority were retained; reconcile partial application before any further changes";
        if retained && !job.detail.contains(RETAINED) {
            job.detail.push_str(&format!(". {RETAINED}"));
        }
        if changed {
            save_plan(&tx, &plan)?;
        }
        if changed || *job != before {
            persist_job(&tx, job)?;
        }
        sql(tx.commit())
    }
}
