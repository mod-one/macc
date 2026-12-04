use super::*;
use crate::{config::CoordinatorConfigResolved, coordinator::model::TaskRegistry, ProjectPaths};
use std::path::Path;

impl Store {
    /// Eagerly register every queued source without switching the runtime registry or queue cursor.
    /// Called after receipt and before claiming work, so restart/future-plan recovery uses the same queue.
    pub fn refresh_project_instructions(&mut self) -> crate::Result<()> {
        let directives = self.project_instructions()?;
        if !directives.iter().any(|d| d.status == "active") {
            return Ok(());
        }
        let root = self.root.clone();
        let config = crate::load_canonical_config(&ProjectPaths::from_root(&root).config_path)?;
        let cfg = CoordinatorConfigResolved::resolve(config.automation.coordinator.as_ref());
        let configured = config
            .automation
            .coordinator
            .as_ref()
            .map(|c| c.prd_files.clone())
            .unwrap_or_default();
        let sources = if configured.is_empty() {
            vec![cfg.prd_file.clone().unwrap_or_else(|| "prd.json".into())]
        } else {
            configured
        };
        // Registration validates cross-PRD references only. This registry is never installed or
        // used to dispatch; the real merged/blocked status stays in the queue's scoped registries.
        let mut known = TaskRegistry::default();
        known.extra.insert(
            "queue_blocked_dependencies".into(),
            json!(crate::prd_queue::plan_registry::validation_dependencies(
                &root
            )?),
        );
        for source in sources {
            match self.ensure_plan(&root, Path::new(&source), &cfg.reference_branch, &known) {
                Ok(plan) => self.inherit_project_instructions(&plan)?,
                Err(e) => {
                    for d in directives.iter().filter(|d| {
                        d.status == "active" && d.reference_branch == cfg.reference_branch
                    }) {
                        self.record_instruction_source_error(d, &source, &e.to_string())?;
                    }
                }
            }
        }
        let _fence = self.mutation_lock()?;
        for directive in directives.iter().filter(|d| d.status == "active") {
            self.finish_project_instruction_if_ready(&directive.original.id)?;
        }
        Ok(())
    }

    pub(in crate::coordinator::decisions) fn inherit_project_instructions(
        &mut self,
        plan: &Plan,
    ) -> crate::Result<()> {
        if self.instruction_records()?.is_empty()
            || !self.project_instruction_plan_configured(plan)?
        {
            return Ok(());
        }
        let jobs = self.supervisor_responses()?;
        for d in self.project_instructions()?.into_iter().filter(|d| {
            d.status == "active"
                && d.project_id == plan.project_id
                && d.reference_branch == plan.reference_branch
        }) {
            let record_key = format!("{PLAN_PREFIX}{}", digest(&(&d.id, d.version, &plan.source)));
            let previous: Option<ProjectInstructionPlan> = sql(self
                .db
                .query_row(
                    "SELECT value FROM metadata WHERE key=?1",
                    [record_key],
                    |r| r.get::<_, String>(0),
                )
                .optional())?
            .map(|s| decode(&s))
            .transpose()?;
            let current_digest = digest(&plan.graph);
            if let Some(record) = &previous {
                if record.graph_digest == current_digest
                    && record.plan_id.as_deref() == Some(&plan.id)
                {
                    // Pending work and terminal results are durable. Repeated polls never spend
                    // tokens reinterpreting an unchanged plan/directive pair.
                    if record.response_id.is_none() && record.status == "no_change" {
                        if record.source_error.is_some() {
                            let mut restored = record.clone();
                            restored.source_error = None;
                            let _fence = self.mutation_lock()?;
                            self.save_instruction_plan(&restored)?;
                        }
                        continue;
                    }
                    if record
                        .response_id
                        .as_ref()
                        .is_some_and(|id| jobs.iter().any(|j| &j.id == id))
                    {
                        if record.source_error.is_some() {
                            let mut restored = record.clone();
                            restored.source_error = None;
                            restored.status = "pending".into();
                            let _fence = self.mutation_lock()?;
                            self.save_instruction_plan(&restored)?;
                        }
                        continue;
                    }
                }
            }
            let id = digest(&(
                "project-instruction",
                &d.id,
                d.version,
                &plan.id,
                plan.graph_version,
            ));
            let key = format!("supervisor-response:{id}");
            let exists: bool = sql(self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM metadata WHERE key=?1)",
                [&key],
                |r| r.get(0),
            ))?;
            if exists {
                // Recover a legacy error row which discarded its job link.
                self.restore_instruction_job(&d, plan, &id, &current_digest)?;
                continue;
            }
            let empty = super::super::graph::tasks(&plan.graph)?.is_empty();
            let item = ProjectInstructionPlan {
                directive_id:d.id.clone(),directive_version:d.version,plan_id:Some(plan.id.clone()),source:plan.source.clone(),
                response_id:(!empty).then_some(id.clone()),graph_digest:current_digest,
                status:if empty {"no_change"} else {"pending"}.into(),
                detail:if empty {"No task contracts to reconcile"} else {"Queued for immediate plan-scoped reconciliation; no execution or approval implied"}.into(),
                source_error:None,
            };
            let _fence = self.mutation_lock()?;
            self.save_instruction_plan(&item)?;
            if empty {
                continue;
            }
            // JSON construction keeps this producer compatible with optional execution-progress
            // fields added to the shared response model; authority fields are all explicit.
            let job: SupervisedResponse = serde_json::from_value(json!({
                "id":id,"plan_id":plan.id,"decision_id":d.original.id,"answer_version":d.version,
                "status":"queued","recorded_at":now(),"delivered_at":null,"acknowledged_at":null,"applied_at":null,
                "interpretation":"","detail":item.detail,"proposal_decision_id":null,"original":d.original,
                "policy_digest":d.policy_digest,"context_digest":null,"prompt_digest":null,"owner":null,
                "lease_until":0,"attempts":0,"legacy":false,"proposal":null,"configuration_applied":false
            })).map_err(|e|error(e.to_string()))?;
            let tx = sql(self
                .db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
            sql(tx.execute(
                "INSERT OR IGNORE INTO metadata(key,value) VALUES(?1,?2)",
                rusqlite::params![
                    format!("project-instruction-response:{id}"),
                    format!("{PREFIX}{}:{}", d.id, d.version)
                ],
            ))?;
            if sql(tx.execute(
                "INSERT OR IGNORE INTO metadata(key,value) VALUES(?1,?2)",
                rusqlite::params![key, encode(&job)?],
            ))? != 0
            {
                event(&tx, &plan.id, "supervisor.response", &job)?;
            }
            sql(tx.commit())?;
        }
        Ok(())
    }
}
