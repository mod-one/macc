//! Durable handoff between independent verification, publication and worker recovery.
use super::{
    io,
    repair::{git, Diagnosis},
    report::{slug, write_json, Intervention},
    workspace::Target,
};
use macc_core::{
    coordinator::{
        decisions as dm,
        integration::{publish_commit, PublishOutcome},
    },
    supervisor::incident::Incident,
    MaccError, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, PartialEq)]
pub(super) struct Scope {
    plan: String,
    contracts: std::collections::BTreeMap<String, String>,
}

impl Scope {
    pub fn capture(root: &Path, ids: &[String]) -> Result<Option<Self>> {
        if !dm::policy(root)?.enabled {
            return Ok(None);
        }
        let (_, plan) = dm::active_plan(root)?;
        Ok(Some(Self {
            contracts: plan.repair_contracts(ids)?,
            plan: plan.id,
        }))
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Candidate {
    pub incident: String,
    #[serde(default)]
    origin_incident: Option<String>,
    scope: Option<Scope>,
    pub base: String,
    pub branch: Option<String>,
    pub commit: String,
    pub source: Value,
    pub paths: Vec<String>,
    pub worktree: PathBuf,
    pub diagnosis: Diagnosis,
    pub proof: String,
    pub decisions: Vec<dm::DecisionRef>,
    pub rounds: u32,
    pub validation: Vec<String>,
    pub preexisting: Vec<String>,
    independent: bool,
    tested: bool,
    #[serde(default)]
    published: Option<Value>,
}

pub(super) fn pending(status: &str) -> bool {
    matches!(
        status,
        "awaiting_approval" | "integration_deferred" | "resume_pending"
    )
}

pub(super) fn inspect(
    paths: &macc_core::ProjectPaths,
    config: Option<&macc_core::config::CoordinatorConfig>,
) -> Result<Option<Incident>> {
    macc_core::supervisor::incident::inspect_with_retained_roots(paths, config, |id| {
        Ok(Candidate::load(&paths.root, id)?
            .map(|c| c.diagnosis.task_ids)
            .unwrap_or_default())
    })
}

pub(super) enum Authority {
    Granted(Value, Option<macc_core::fs_lock::AdvisoryLock>),
    Waiting(String),
}

impl Candidate {
    fn file(root: &Path, id: &str) -> PathBuf {
        root.join(".macc/state/supervisor-candidates")
            .join(format!("{}.json", slug(id)))
    }

    pub fn load(root: &Path, id: &str) -> Result<Option<Self>> {
        let file = Self::file(root, id);
        let bytes = match std::fs::read(&file) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io(&file, e)),
        };
        let candidate: Self = serde_json::from_slice(&bytes)
            .map_err(|e| MaccError::Validation(format!("Invalid candidate receipt: {e}")))?;
        if candidate.incident != id {
            return Err(MaccError::Validation("Candidate incident changed".into()));
        }
        Ok(Some(candidate))
    }

    /// Reuse a published repair if a later coordinator epoch failed its worker
    /// handoff. Ordinary implementation failures still get their own diagnosis.
    pub fn for_incident(root: &Path, incident: &Incident) -> Result<Option<Self>> {
        if let Some(saved) = Self::load(root, &incident.id)? {
            return Ok(Some(saved));
        }
        for task in &incident.tasks {
            let runtime = &task.task_runtime;
            if !runtime
                .last_error
                .iter()
                .chain(&runtime.last_error_message)
                .chain(&runtime.unmet_preconditions)
                .any(|s| s.contains(dm::REPAIR_HANDOFF_CODE))
            {
                continue;
            }
            let binding = runtime
                .extra
                .get(macc_core::coordinator::repair_handoff::CANDIDATE_KEY);
            let Some(origin) = binding.and_then(|v| v["incident"].as_str()) else {
                continue;
            };
            let Some(mut candidate) = Self::load(root, origin)? else {
                continue;
            };
            if !candidate.was_published()
                || !candidate.diagnosis.task_ids.contains(&task.id)
                || binding.and_then(|v| v["candidate"].as_str()) != Some(candidate.commit.as_str())
            {
                continue;
            }
            candidate.origin_incident = Some(origin.to_owned());
            candidate.incident = incident.id.clone();
            candidate.diagnosis.task_ids.retain(|id| id == &task.id);
            write_json(&Self::file(root, &candidate.incident), &json!(candidate))?;
            return Ok(Some(candidate));
        }
        Ok(None)
    }

    pub fn owns_worktree(&self) -> bool {
        self.origin_incident.is_none()
    }

    pub fn retain(
        root: &Path,
        target: &Target,
        report: &Intervention,
        proof: String,
        decisions: Vec<dm::DecisionRef>,
        scope: Option<Scope>,
        config: &macc_core::supervisor::SupervisorConfig,
    ) -> Result<Self> {
        let worktree = report
            .worktree
            .as_deref()
            .ok_or_else(|| MaccError::Validation("Missing repair worktree".into()))?;
        let source = report
            .repair_evidence
            .clone()
            .ok_or_else(|| MaccError::Validation("Missing verified source".into()))?;
        let (commit, paths) = freeze(worktree, target, &report.incident, &source)?;
        let candidate = Self {
            incident: report.incident.id.clone(),
            origin_incident: None,
            base: target.base.clone(),
            branch: target.branch.clone(),
            commit,
            source,
            paths,
            worktree: worktree.into(),
            diagnosis: report
                .diagnosis
                .clone()
                .ok_or_else(|| MaccError::Validation("Missing repair diagnosis".into()))?,
            proof,
            decisions,
            scope,
            rounds: report.repair_rounds,
            validation: report.validation.clone(),
            preexisting: report.preexisting_failures.clone(),
            independent: config.ai_verification_enabled,
            tested: config.tests_enabled,
            published: None,
        };
        // Pin before saving the receipt so Git GC cannot discard a deferred commit.
        git(
            root,
            &[
                "update-ref",
                &format!("refs/macc/supervisor-candidates/{}", candidate.commit),
                &candidate.commit,
            ],
        )?;
        write_json(&Self::file(root, &candidate.incident), &json!(candidate))?;
        // Move only the owned repair branch. The verified index already contains this tree.
        git(
            worktree,
            &["update-ref", "HEAD", &candidate.commit, &candidate.base],
        )?;
        Ok(candidate)
    }

    /// Rebuild only autonomous candidates. Never transfer an approval, decision
    /// binding or publication receipt onto a new commit.
    pub fn can_replay(
        &self,
        root: &Path,
        target: &Target,
        config: &macc_core::supervisor::SupervisorConfig,
    ) -> Result<bool> {
        if self.was_published()
            || !self.owns_worktree()
            || self.scope.is_some()
            || !self.decisions.is_empty()
            || self.branch.is_none()
            || self.branch != target.branch
            || self.base == target.base
            || !config.repair_enabled
            || !(config.tests_enabled || config.ai_verification_enabled)
            || dm::policy(root)?.enabled
            || !self.worktree.is_dir()
        {
            return Ok(false);
        }
        let base = git(root, &["merge-base", &target.base, &self.commit])?;
        if base != self.base {
            return Ok(false);
        }
        let tree = git(root, &["rev-parse", &format!("{}^{{tree}}", self.commit)])?;
        Ok(self.source["index_tree"] == tree
            && git(root, &["rev-parse", &format!("{}^", self.commit)])? == self.base
            && git(&self.worktree, &["rev-parse", "HEAD"])? == self.commit
            && git(&self.worktree, &["write-tree"])? == tree
            && super::workspace::snapshot(&self.worktree)? == self.source["content_tree"])
    }

    pub fn archive_for_revalidation(&self, root: &Path, dir: &Path) -> Result<()> {
        let path = Self::file(root, &self.incident);
        if Self::load(root, &self.incident)?
            .is_none_or(|saved| saved.commit != self.commit || saved.was_published())
        {
            return Err(MaccError::Validation(
                "Candidate changed during reconciliation".into(),
            ));
        }
        // The commit remains protected by its original private Git ref.
        std::fs::rename(&path, dir.join("superseded-candidate.json")).map_err(|e| io(&path, e))
    }

    pub fn was_published(&self) -> bool {
        self.published.is_some()
    }

    pub fn record_publication(&mut self, root: &Path, authority: Value) -> Result<()> {
        self.published = Some(authority);
        write_json(&Self::file(root, &self.incident), &json!(self))
    }

    pub fn check(
        &self,
        root: &Path,
        config: &macc_core::supervisor::SupervisorConfig,
    ) -> Result<()> {
        if !config.repair_enabled
            || (config.ai_verification_enabled && !self.independent)
            || (config.tests_enabled
                && (!self.tested
                    || self.validation != super::repair::validation_commands(root, config)?))
        {
            return Err(MaccError::Validation(
                "Current validation or repair policy differs from the candidate evidence".into(),
            ));
        }
        if self.was_published() {
            if let Some(scope) = &self.scope {
                let (_, plan) = dm::active_plan(root)?;
                let contracts = plan.repair_contracts(&self.diagnosis.task_ids)?;
                if scope.plan != plan.id
                    || contracts
                        .iter()
                        .any(|(id, digest)| scope.contracts.get(id) != Some(digest))
                {
                    return Err(MaccError::Validation("Task contract changed after publication; reconcile before resuming the worker".into()));
                }
            }
        }
        let tree = git(root, &["rev-parse", &format!("{}^{{tree}}", self.commit)])?;
        if self.source["index_tree"] != tree
            || git(root, &["rev-parse", &format!("{}^", self.commit)])? != self.base
        {
            return Err(MaccError::Validation(
                "Saved candidate disagrees with its verified Git tree or parent".into(),
            ));
        }
        Ok(())
    }

    pub fn authorize(&self, root: &Path) -> Result<Authority> {
        let policy = dm::policy(root)?;
        if !policy.enabled {
            if self.scope.is_some() || !self.decisions.is_empty() {
                return Err(MaccError::Validation(
                    "Decision management is disabled for a candidate with recorded source requests"
                        .into(),
                ));
            }
            return Ok(Authority::Granted(
                json!({"origin":"configured_supervisor","commit":self.commit,"policy":policy}),
                None,
            ));
        }
        let mut authority = vec![];
        let (mut store, plan) = dm::active_plan(root)?;
        let contracts = plan.repair_contracts(&self.diagnosis.task_ids)?;
        if self
            .scope
            .as_ref()
            .is_some_and(|s| s.plan != plan.id || s.contracts != contracts)
        {
            return Err(MaccError::Validation(
                "PRD or task contracts changed after candidate verification".into(),
            ));
        }
        for id in &self.diagnosis.task_ids {
            if let Some(wait) = dm::pending_for_task(root, id)? {
                if !self
                    .decisions
                    .iter()
                    .any(|r| r.id == wait.id && r.version == wait.version)
                    && store.decision(&wait.id)?.request.idempotency_key != self.key(id)
                {
                    return Ok(Authority::Waiting(format!(
                        "Decision {} v{}: {}",
                        wait.id, wait.version, wait.question
                    )));
                }
            }
            let option = format!("publish-{}", self.commit);
            let request=serde_json::from_value(json!({
                "idempotency_key":self.key(id),"task_id":id,"topic":self.key(id),
                "question":format!("Publish verified prerequisite repair {} for {id}?",self.commit),
                "context":format!("Verified tree {} against {}. {}",self.source["index_tree"],self.base,self.proof),
                "affected_paths":self.paths,"investigated":self.paths,"risk":"low",
                "options":[{"id":option,"label":"Publish this exact candidate"},{"id":"retain","label":"Keep this candidate unpublished"}],
                "recommended_option_id":option,"recommendation":"Publish the independently recorded candidate under the current project policy."
            })).map_err(|e|MaccError::Validation(e.to_string()))?;
            let decision = store.submit(&plan, request, "supervisor", "coordinator", &policy)?;
            let resolution = decision.resolution.as_ref().filter(|r| {
                decision.status == "resolved"
                    && !r.advisory
                    && r.selected_option_id.as_deref() == Some(option.as_str())
                    && r.conditions.is_empty()
            });
            if resolution.is_none() {
                return Ok(Authority::Waiting(format!(
                    "Decision {} v{} ({}) must authorize candidate {} for {id}",
                    decision.id, decision.version, decision.status, self.commit
                )));
            }
            authority.push(dm::DecisionRef {
                id: decision.id,
                version: decision.version,
            });
        }
        let guard = store.repair_publication_guard(
            dm::RepairPublication {
                plan_id: &plan.id,
                tasks: &self.diagnosis.task_ids,
                changed: &self.paths,
                commit: &self.commit,
            },
            &authority,
            &self.decisions,
            &policy,
        )?;
        Ok(Authority::Granted(
            json!({"plan":plan.id,"commit":self.commit,"tree":self.source["index_tree"],"decisions":authority,"source_requests":self.decisions,"policy":policy}),
            Some(guard),
        ))
    }
    fn key(&self, id: &str) -> String {
        format!("repair-{}-{id}", self.commit)
    }

    pub fn publish(&self, root: &Path, current: &Target) -> Result<()> {
        if self.branch != current.branch {
            return Err(MaccError::Validation(
                "Configured publication branch changed".into(),
            ));
        }
        let ancestor = macc_core::git::run_git_output_mapped(
            root,
            &["merge-base", "--is-ancestor", &self.commit, &current.base],
            "inspect published candidate",
        )?;
        if ancestor.status.success() {
            return self.verify_files(root, &current.base);
        }
        if self.was_published() {
            return Err(MaccError::Validation(format!("Previously published candidate {} is missing from the reference; reconcile its history",self.commit)));
        }
        if current.base != self.base {
            return Err(MaccError::Validation(format!(
                "Reference advanced from {} to {}; integration deferred for {}",
                self.base, current.base, self.commit
            )));
        }
        match &self.branch {
            Some(branch) => match publish_commit(
                root,
                branch,
                &self.commit,
                &self.base,
                std::slice::from_ref(&self.worktree),
            )? {
                PublishOutcome::Published { .. } | PublishOutcome::UpToDate => Ok(()),
                other => Err(MaccError::Validation(format!(
                    "Candidate {} integration deferred: {other:?}",
                    self.commit
                ))),
            },
            None => git(
                root,
                &["merge", "--ff-only", "--no-overwrite-ignore", &self.commit],
            )
            .map(|_| ()),
        }
    }

    pub fn verify_files(&self, repo: &Path, revision: &str) -> Result<()> {
        dm::RepairBinding {
            integrated: None,
            candidate: self.commit.clone(),
            revision: self.base.clone(),
            paths: self.paths.clone(),
        }
        .verify_files(repo, revision)
    }
}

pub(super) fn checked_paths(worktree: &Path) -> Result<Vec<String>> {
    let paths = git(
        worktree,
        &["diff", "--cached", "--no-renames", "--name-only", "-z"],
    )?
    .split_terminator('\0')
    .map(str::to_owned)
    .collect::<Vec<_>>();
    if paths.iter().any(|p| {
        p == "prd.json"
            || p.ends_with(".prd.json")
            || p.starts_with(".macc/")
            || p == ".env"
            || p.starts_with(".env.")
    }) {
        return Err(MaccError::Validation(
            "Repair changed protected task/state/secret files".into(),
        ));
    }
    Ok(paths)
}

pub(super) fn freeze(
    worktree: &Path,
    target: &Target,
    incident: &Incident,
    source: &Value,
) -> Result<(String, Vec<String>)> {
    super::repair_changes::prepare(worktree, incident)?;
    super::repair_evidence::verified(worktree, source)?;
    if source["head"] != target.base {
        return Err(MaccError::Validation(
            "Candidate was not prepared on the recorded base".into(),
        ));
    }
    let paths = checked_paths(worktree)?;
    let tree = source["index_tree"]
        .as_str()
        .ok_or_else(|| MaccError::Validation("Missing candidate tree".into()))?;
    let commit = git(
        worktree,
        &[
            "commit-tree",
            tree,
            "-p",
            &target.base,
            "-m",
            "fix: resolve coordinator incident through supervisor intervention",
        ],
    )?;
    Ok((commit, paths))
}
