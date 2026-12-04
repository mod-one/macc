//! Source failures are observations, not replacements for durable job provenance.
use super::*;

impl Store {
    pub(super) fn record_instruction_source_error(
        &mut self,
        directive: &ProjectInstruction,
        source: &str,
        reason: &str,
    ) -> crate::Result<()> {
        let _fence = self.mutation_lock()?;
        let key = format!(
            "{PLAN_PREFIX}{}",
            digest(&(&directive.id, directive.version, source))
        );
        let previous: Option<String> = sql(self
            .db
            .query_row("SELECT value FROM metadata WHERE key=?1", [key], |r| {
                r.get(0)
            })
            .optional())?;
        let mut item = previous
            .map(|raw| decode::<ProjectInstructionPlan>(&raw))
            .transpose()?
            .unwrap_or(ProjectInstructionPlan {
                directive_id: directive.id.clone(),
                directive_version: directive.version,
                plan_id: None,
                source: source.into(),
                response_id: None,
                graph_digest: String::new(),
                status: "error".into(),
                detail: reason.into(),
                source_error: None,
            });
        item.source_error = Some(reason.into());
        self.save_instruction_plan(&item)
    }

    pub(super) fn restore_instruction_job(
        &mut self,
        directive: &ProjectInstruction,
        plan: &Plan,
        id: &str,
        graph_digest: &str,
    ) -> crate::Result<()> {
        let _fence = self.mutation_lock()?;
        let job = self
            .supervisor_responses()?
            .into_iter()
            .find(|job| job.id == id)
            .ok_or_else(|| error("Project instruction recovery lost its response job"))?;
        if job.plan_id != plan.id
            || job.original != directive.original
            || !self.check_project_instruction_response(&job)?
        {
            return Err(error("Project instruction recovery provenance mismatch"));
        }
        self.save_instruction_plan(&ProjectInstructionPlan {
            directive_id: directive.id.clone(),
            directive_version: directive.version,
            plan_id: Some(plan.id.clone()),
            source: plan.source.clone(),
            response_id: Some(id.into()),
            graph_digest: graph_digest.into(),
            status: "pending".into(),
            detail: job.detail,
            source_error: None,
        })
    }
}
