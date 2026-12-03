use super::*;

impl Store {
    /// Once per attributable legacy response, only while its actual task is blocked.
    /// This records a recovery request, never manufactures another human answer.
    pub fn recover_legacy_supervisor_responses(&mut self) -> crate::Result<usize> {
        let p = policy(&self.root)?;
        if !p.enabled {
            return Ok(0);
        }
        let _lock = self.mutation_lock()?;
        let mut recovered = 0;
        let handled = self
            .supervisor_responses()?
            .into_iter()
            .map(|j| j.decision_id)
            .collect::<std::collections::BTreeSet<_>>();
        for mut plan in self.plans()? {
            let Ok(registry) = registry_for_plan(&self.root, &plan) else {
                continue;
            };
            let mut seen = std::collections::BTreeSet::new();
            for mut d in self.decisions(&plan.id)?.into_iter().rev() {
                if handled.contains(&d.id) {
                    continue;
                }
                if !matches!(d.status.as_str(), "resolved" | "awaiting_effects") {
                    continue;
                }
                let Some(r) = &d.resolution else { continue };
                if r.response_mode.is_some()
                    || r.selected_option_id.is_some()
                    || r.advisory
                    || !r.origin.starts_with("human")
                    || !matches!(r.outcome.as_str(), "" | "answer")
                    || matches!(d.request.kind.as_str(), "approval" | "authorization")
                {
                    continue;
                }
                let Some(task) = registry
                    .find_task(&d.request.task_id)
                    .filter(|t| t.state == "blocked")
                else {
                    continue;
                };
                if !seen.insert(task.id.clone()) {
                    continue;
                }
                if crate::coordinator::phase_diagnostics::decision_wait_id(task)
                    .is_some_and(|id| id != d.id)
                {
                    continue;
                }
                let recovery_key = format!("supervisor-legacy:{}:{}", d.id, d.version);
                let exists: Option<String> = sql(self
                    .db
                    .query_row(
                        "SELECT value FROM metadata WHERE key=?1",
                        [&recovery_key],
                        |r| r.get(0),
                    )
                    .optional())?;
                if exists.is_some() {
                    continue;
                }
                // Expired answers and changed task contracts are evidence, not reusable authority.
                if d.request.expires_at.as_ref().is_some_and(|s| {
                    chrono::DateTime::parse_from_rfc3339(s)
                        .is_ok_and(|at| at.timestamp() <= chrono::Utc::now().timestamp())
                }) || d.subject_digest
                    != digest(&super::super::graph::contract(super::super::graph::task(
                        &plan.graph,
                        &task.id,
                    )?))
                {
                    continue;
                }
                d.version += 1;
                d.status = "awaiting_supervisor".into();
                plan.decision_epoch += 1;
                let tx = sql(self
                    .db
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
                sql(tx.execute(
                    "UPDATE requests SET payload=?2 WHERE id=?1",
                    rusqlite::params![d.id, encode(&d)?],
                ))?;
                sql(tx.execute(
                    "INSERT INTO metadata(key,value) VALUES(?1,?2)",
                    rusqlite::params![recovery_key, now()],
                ))?;
                save_plan(&tx, &plan)?;
                event(
                    &tx,
                    &plan.id,
                    "decision.lifecycle",
                    &json!({"action":"legacy_response_reconciliation","origin":"legacy_reconciliation","decision":d}),
                )?;
                enqueue(&tx, &d, &p, true)?;
                sql(tx.commit())?;
                recovered += 1;
            }
        }
        Ok(recovered)
    }
}
