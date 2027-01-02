//! A published repair is final on the reference. Only reconcile and validate
//! its combination with the retained worker, in disposable checkouts.
use super::super::{
    candidate::Candidate, repair_evidence, report, tool_pool, worker_patch, workspace,
};
use super::{Agent, CandidateVerdict, Intervention, Progress, VERIFICATION_FILE};
use macc_core::{
    config::CanonicalConfig,
    coordinator::{
        model::Task,
        repair_handoff::{ConflictResolver, Published},
    },
    MaccError, Result,
};
use serde_json::json;
use std::path::Path;

struct Resolver<'a> {
    progress: &'a Progress<'a>,
    canonical: &'a CanonicalConfig,
    candidate: &'a Candidate,
    attempt: u32,
    contract: String,
}

impl Resolver<'_> {
    // Clean handoffs must still work without contacting any provider.
    fn agent(&self) -> Result<Box<Agent>> {
        let p = self.progress;
        p.policy.ensure_not_stopped(p.paths)?;
        match tool_pool::select(p.paths, self.canonical, p.config)? {
            tool_pool::Selection::Available(agent) => Ok(agent),
            unavailable => Err(MaccError::Validation(unavailable.message().unwrap())),
        }
    }
}

#[async_trait::async_trait]
impl ConflictResolver for Resolver<'_> {
    fn stage_authority(&self) -> Result<String> {
        Ok(json!([self.contract, self.candidate.commit, self.candidate.paths]).to_string())
    }

    fn technical_attempts(&self) -> usize {
        self.progress.config.max_repair_rounds.clamp(2, 10) as usize
    }

    fn require_combined_resolution(&self) -> bool {
        true
    }

    async fn resolve(&self, checkout: &Path, stage: &str, conflicts: &[String]) -> Result<()> {
        self.resolve_remaining(checkout, stage, conflicts, 1).await
    }

    async fn resolve_remaining(
        &self,
        checkout: &Path,
        stage: &str,
        conflicts: &[String],
        attempt: usize,
    ) -> Result<()> {
        if let Some(path) = conflicts.iter().find(|p| !self.candidate.paths.contains(p)) {
            return Err(MaccError::Validation(format!(
                "Conflict outside the published repair: {path}. Worker preserved."
            )));
        }
        let agent = self.agent()?;
        worker_patch::prepare_checkout(&self.progress.paths.root, checkout, Some(&agent))?;
        let mut resolver = workspace::advance::Resolver::new(&agent, self.progress, self.attempt)
            .ok_or_else(|| {
            MaccError::Validation(
                "Automatic conflict resolution requires independent verification or project tests"
                    .into(),
            )
        })?;
        resolver.contract = self.contract.clone();
        resolver
            .resolve_remaining(checkout, stage, conflicts, attempt)
            .await
    }
}

pub(in super::super) async fn preview(
    canonical: &CanonicalConfig,
    progress: &Progress<'_>,
    report: &mut Intervention,
    candidate: &Candidate,
    task: &mut Task,
    reference: &str,
) -> Result<Published> {
    let root = &progress.paths.root;
    let resolver = Resolver {
        progress,
        canonical,
        candidate,
        attempt: report.attempt,
        contract: super::contract::authority(root, report, &candidate.diagnosis)?,
    };
    progress.step(
        report,
        format!("Reconciling published repair with {} in isolation", task.id),
    )?;
    let plan = Published::preview(
        root,
        task,
        reference,
        &candidate.commit,
        &candidate.paths,
        Some(&resolver),
    )
    .await?;
    if !plan.needs_validation() {
        return Ok(plan);
    }
    let config = progress.config;
    let agent = config
        .ai_verification_enabled
        .then(|| resolver.agent())
        .transpose()?;
    if agent.is_none() && (!config.tests_enabled || candidate.validation.is_empty()) {
        return Err(MaccError::Validation("Jointly modified files require independent verification or project tests. Worker preserved.".into()));
    }
    let temp = tempfile::tempdir().map_err(|e| super::io(root, e))?;
    let dest = temp.path();
    plan.checkout(root, dest)?;
    worker_patch::prepare_checkout(root, dest, agent.as_deref())?;
    super::contract::validate_integrated(dest, task)?;
    let validated = repair_evidence::snapshot(dest)?;
    let binding = plan.binding();
    let result = binding.integrated.as_ref().expect("joint repair");
    if validated["head"] != result.reference
        || validated["content_tree"] != result.content
        || validated["index_tree"] != result.content
    {
        return Err(MaccError::Validation(
            "Integrated worker checkout changed before verification".into(),
        ));
    }
    let phase = format!("handoff-{}", report::slug(&task.id));
    if config.tests_enabled {
        for (i, command) in candidate.validation.iter().enumerate() {
            progress.policy.ensure_not_stopped(progress.paths)?;
            progress.step(
                report,
                format!("Testing combined worker changes: {command}"),
            )?;
            let log = progress.dir.join(format!("{phase}-validation-{i}.log"));
            if !super::run_validation(dest, command, &log, config.validation_timeout_seconds)
                .await?
                .success()
            {
                return Err(MaccError::Validation(format!(
                    "Combined worker validation failed: {command}. Worker preserved. See {}",
                    log.display()
                )));
            }
            repair_evidence::verified(dest, &validated)?;
        }
    }
    let mut evidence =
        json!({"task":task.id,"binding":binding,"original":plan.original(),"verified":validated});
    if let Some(agent) = agent {
        progress.policy.ensure_not_stopped(progress.paths)?;
        report.tool = Some(agent.id.clone());
        report.model = Some(agent.model.clone());
        report.effort = Some(agent.effort.clone());
        progress.step(
            report,
            format!(
                "Verifying combined changes for {} with {}",
                task.id, agent.id
            ),
        )?;
        let original = super::git(root, &["rev-parse", plan.original()])?;
        let index = super::git(root, &["rev-parse", &format!("{}-index", plan.original())])?;
        let prompt=format!("Independently verify the combined worker changes for {}. HEAD is the published reference. Inspect git diff --cached and compare the retained snapshot {original}, its parent and original index {index} against the resulting commit {}, index tree {} and staged combined content. Check each published path {} against repair {}. Reject lost changes, obsolete claims or regressions. Do not edit source, commit or claim task completion. Write only {VERIFICATION_FILE} as JSON {{\"candidate_verdict\":\"verified|defective|needs_decision\",\"explanation\":\"concrete evidence\"}}. Repair context: {}",task.id,binding.revision,result.index,json!(binding.paths),candidate.commit,candidate.diagnosis.summary);
        super::remove_response(&dest.join(VERIFICATION_FILE))?;
        let prompt = format!("{prompt}\nScoped PRD and decisions: {}", resolver.contract);
        let label = format!("{phase}-verification");
        agent.run(dest, &prompt, progress.dir, &label).await?;
        let verdict =
            super::verification_response(&agent, dest, progress.dir, &label, &validated).await?;
        repair_evidence::verified(dest, &validated)?;
        if verdict.candidate_verdict != CandidateVerdict::Verified
            || verdict.explanation.trim().is_empty()
        {
            return Err(MaccError::Validation(format!(
                "Combined changes were not verified. Worker preserved. {}",
                verdict.explanation
            )));
        }
        evidence["verification"] = json!(verdict.explanation);
    }
    if resolver.contract != super::contract::authority(root, report, &candidate.diagnosis)? {
        return Err(MaccError::Validation(
            "Published repair authority changed during validation. Worker preserved.".into(),
        ));
    }
    report::write_json(
        &progress.dir.join(format!("{phase}-verified.json")),
        &evidence,
    )?;
    Ok(plan)
}
