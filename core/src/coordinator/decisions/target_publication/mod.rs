//! Versioned changes to a qualification task owned by a different PRD.
//! A graph commit, its Git projection, and execution of qualification are distinct facts.
use super::{store::*, *};
mod recovery;
use crate::{coordinator::model::TaskRegistry, Result};
pub use recovery::recover_target_publications;
pub(crate) use recovery::replay_approved_publications;
use rusqlite::TransactionBehavior;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Component, Path},
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TargetEdit {
    pub source: String,
    pub task_id: String,
    pub append_step: String,
}

// Older performers described this operation in option prose. It can identify
// a draft for review, but cannot establish which plan version was approved.
fn legacy_step(consequence: &str) -> Option<(&str, &str)> {
    let (task, step) = consequence
        .strip_prefix("Append to ")?
        .split_once(".steps: ")?;
    (!task.is_empty() && !step.trim().is_empty()).then_some((task, step))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TargetPublication {
    pub edit: TargetEdit,
    pub plan_id: String,
    pub base_version: u64,
    pub previous_steps: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
}

impl TargetPublication {
    pub fn diff(&self) -> String {
        if self.previous_steps.contains(&self.edit.append_step) {
            return format!(
                "{} · {} · plan v{}\nStep already present: {}",
                self.edit.source, self.edit.task_id, self.base_version, self.edit.append_step
            );
        }
        format!(
            "{} · {} · plan v{}\n{}\n+ {}",
            self.edit.source,
            self.edit.task_id,
            self.base_version,
            self.previous_steps
                .iter()
                .map(|s| format!("  {s}"))
                .collect::<Vec<_>>()
                .join("\n"),
            self.edit.append_step
        )
    }

    fn patch(&self, key: String) -> Patch {
        let mut steps = self.previous_steps.clone();
        steps.push(self.edit.append_step.clone());
        Patch {
            plan_id: self.plan_id.clone(),
            base_graph_version: self.base_version,
            reason: format!(
                "Publish approved qualification step for {}",
                self.edit.task_id
            ),
            idempotency_key: key,
            decision_refs: vec![],
            metadata_changes: Default::default(),
            operations: vec![Operation::UpdateTask {
                task_id: self.edit.task_id.clone(),
                changes: BTreeMap::from([("steps".into(), json!(steps))]),
            }],
        }
    }
}

impl Decision {
    pub fn publication_notice(&self) -> Option<String> {
        if self.publications.is_empty() {
            return None;
        }
        match self.status.as_str() {
            "awaiting_publication" => {
                let (_, binding) = self.selected_publication()?;
                Some(format!(
                    "Decision approved · qualification PRD publication pending in {}",
                    binding.edit.source
                ))
            }
            "pending_human" if self.requires_human_renewal => {
                Some("Qualification PRD change requires confirmation. Review the current diff in the Inbox.".into())
            }
            "resolved" => {
                let (_, binding) = self.selected_publication()?;
                Some(format!(
                    "Qualification PRD {} published in {}. Staging and qualification retain their own checks.",
                    binding.edit.source, binding.git_commit.as_deref()?
                ))
            }
            _ => None,
        }
    }

    pub(super) fn selected_publication(&self) -> Option<(&str, &TargetPublication)> {
        let r = self.resolution.as_ref()?;
        let id = r.selected_option_id.as_deref()?;
        self.publications.get(id).map(|p| (id, p))
    }

    pub(super) fn mark_publication_pending(&mut self) {
        if self.status == "resolved"
            && self.selected_publication().is_some()
            && self
                .resolution
                .as_ref()
                .is_some_and(|r| !r.advisory && matches!(r.effects.as_str(), "" | "auto"))
        {
            self.status = "awaiting_publication".into();
        }
    }
}

impl Store {
    fn prepare_target(
        &mut self,
        owner: &Plan,
        edit: &TargetEdit,
        request: &Request,
    ) -> Result<TargetPublication> {
        let source = &edit.source;
        let path = Path::new(source);
        if source == &owner.source
            || path.extension().and_then(|s| s.to_str()) != Some("json")
            || path
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
            || path.iter().any(|c| c == ".git" || c == ".macc")
            || path.components().collect::<std::path::PathBuf>().to_str() != Some(source)
            || !request.affected_paths.contains(source)
            || edit.append_step.trim().is_empty()
            || request.kind != "decision"
            || !matches!(request.scope.as_str(), "task" | "paths")
        {
            return Err(error("A qualification edit requires an exact project-relative PRD in affected_paths, a target task and a nonempty step"));
        }
        super::graph::projection_path(&self.root, source)?;
        let reference = format!("refs/heads/{}", owner.reference_branch);
        let raw =
            super::projection_git::blob(&self.root, &reference, source)?.ok_or_else(|| {
                error(format!(
                    "Qualification PRD {source} is not committed on {reference}"
                ))
            })?;
        let g: Value = serde_json::from_slice(&raw).map_err(|e| error(format!("{source}: {e}")))?;
        let node = super::graph::task(&g, &edit.task_id)?;
        if node.get("gate").is_some() {
            return Err(error("A qualification edit cannot change an approval gate"));
        }
        let previous_steps: Vec<String> =
            serde_json::from_value(node["steps"].clone()).map_err(|_| {
                error(format!(
                    "{} in {source} requires a steps array",
                    edit.task_id
                ))
            })?;
        let mut dependencies = TaskRegistry::default();
        dependencies.extra.insert(
            "queue_blocked_dependencies".into(),
            json!(crate::prd_queue::plan_registry::validation_dependencies(
                &self.root
            )?),
        );
        let (plan, _) =
            self.register_graph(source.clone(), &owner.reference_branch, g, &dependencies)?;
        if super::projection_git::reference_source(&self.root, &plan)?.as_deref() != Some(&raw) {
            return Err(error(format!(
                "Qualification PRD {source} has local edits. Review them before publication."
            )));
        }
        let preview = TargetPublication {
            edit: edit.clone(),
            plan_id: plan.id.clone(),
            base_version: plan.graph_version,
            previous_steps,
            retained_version: None,
            graph_digest: None,
            git_commit: None,
        };
        if !preview.previous_steps.contains(&edit.append_step) {
            self.preview_patch(&plan, &preview.patch("preview".into()), &Default::default())?;
        }
        Ok(preview)
    }

    pub(super) fn prepare_publications(
        &mut self,
        owner: &Plan,
        request: &Request,
    ) -> Result<BTreeMap<String, TargetPublication>> {
        let mut bindings = BTreeMap::new();
        for option in &request.options {
            if option.target_edit.is_none()
                && request.proposed_patch.is_none()
                && option.proposed_patch.is_none()
                && request
                    .affected_paths
                    .iter()
                    .any(|path| path != &owner.source && path.ends_with(".json"))
                && option
                    .consequences
                    .iter()
                    .any(|line| legacy_step(line).is_some())
            {
                return Err(error("A cross-PRD step in consequences needs target_edit on the option. Supply the exact source path, task_id and append_step so MACC can prepare the diff before approval."));
            }
            if let Some(edit) = &option.target_edit {
                if request.proposed_patch.is_some()
                    || option.proposed_patch.is_some()
                    || option.requires_replan
                {
                    return Err(error("Choose one graph effect for a qualification option"));
                }
                let preview = self.prepare_target(owner, edit, request)?;
                if preview.previous_steps.contains(&edit.append_step) {
                    return Err(error("Qualification step already exists in target plan"));
                }
                bindings.insert(option.id.clone(), preview);
            }
        }
        Ok(bindings)
    }

    fn persist_publication(
        tx: &rusqlite::Transaction<'_>,
        d: &Decision,
        plan: &mut Plan,
    ) -> Result<()> {
        sql(tx.execute(
            "UPDATE requests SET payload=?2 WHERE id=?1",
            rusqlite::params![d.id, encode(d)?],
        ))?;
        plan.decision_epoch += 1;
        save_plan(tx, plan)?;
        event(
            tx,
            &plan.id,
            if d.resolution.is_some() {
                "decision.resolved"
            } else {
                "decision.requested"
            },
            d,
        )
    }

    // Called with the mutation fence. Preserve the previous approval in the event
    // history and use the same Inbox and version check as every human response.
    fn request_publication_review(
        &mut self,
        mut d: Decision,
        mut owner: Plan,
        option: String,
        preview: TargetPublication,
    ) -> Result<()> {
        d.publication_error = None;
        d.publications.insert(option, preview);
        d.version += 1;
        d.status = "pending_human".into();
        d.resolution = None;
        d.requires_human_renewal = true;
        d.reused_from = None;
        let tx = sql(self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate))?;
        Self::persist_publication(&tx, &d, &mut owner)?;
        sql(tx.commit())
    }

    pub(super) fn attempt_publication(&mut self, id: &str) -> Result<()> {
        if let Err(err) = self.recover_publication(id) {
            let _lock = self.mutation_lock()?;
            let mut d = self.decision(id)?;
            let message = err.to_string();
            if d.status == "awaiting_publication" && d.publication_error.as_ref() != Some(&message)
            {
                let mut owner = self.plan(&d.plan_id)?;
                d.publication_error = Some(message);
                let tx = sql(self
                    .db
                    .transaction_with_behavior(TransactionBehavior::Immediate))?;
                Self::persist_publication(&tx, &d, &mut owner)?;
                sql(tx.commit())?;
            }
        }
        Ok(())
    }

    pub(super) fn recover_publication(&mut self, id: &str) -> Result<()> {
        let _lock = self.mutation_lock()?;
        let mut d = self.decision(id)?;
        if d.status != "awaiting_publication" {
            return Ok(());
        }
        let mut owner = self.plan(&d.plan_id)?;
        if digest(&super::graph::contract(super::graph::task(
            &owner.graph,
            &d.request.task_id,
        )?)) != d.subject_digest
        {
            return Err(error(format!(
                "Source task {} changed. Review decision {} before publishing",
                d.request.task_id, id
            )));
        }
        let p = policy(&self.root)?;
        self.verify_human_binding(&d, &p)?;
        self.check_conditions(&d, &p)?;
        let (key, selected) = d
            .selected_publication()
            .ok_or_else(|| error("Missing selected qualification diff"))?;
        let key = key.to_owned();
        let mut selected = selected.clone();
        let mut target = self.plan(&selected.plan_id)?;
        if target.source != selected.edit.source
            || target.reference_branch != owner.reference_branch
        {
            return Err(error("Qualification plan identity changed"));
        }
        if selected.graph_digest.is_none() {
            let mut current = self.prepare_target(&owner, &selected.edit, &d.request)?;
            current.retained_version = selected.retained_version;
            let resolution = d
                .resolution
                .as_ref()
                .ok_or_else(|| error("Missing qualification approval"))?;
            if current != selected
                || matches!(
                    resolution.origin.as_str(),
                    "coordinator_reconciliation" | "verified_existing_policy"
                )
                || p.trust_mode == "secure_approval" && resolution.origin != "human_secure_approval"
            {
                return self.request_publication_review(d, owner, key, current);
            }
            let patch = selected.patch(format!("qualification:{}:{}", d.id, d.version));
            let already = selected.previous_steps.contains(&selected.edit.append_step);
            let graph = if already {
                target.graph.clone()
            } else {
                self.preview_patch(&target, &patch, &Default::default())?
            };
            selected.graph_digest = Some(digest(&graph));
            let tx = sql(self
                .db
                .transaction_with_behavior(TransactionBehavior::Immediate))?;
            if !already {
                super::graph::commit_graph(&tx, &mut target, &patch, graph, &resolution.actor)?;
                // A failed qualification projection only holds its originating task.
                // Generic projection of other plans must still be able to proceed.
                sql(tx.execute("UPDATE outbox SET payload=json_set(payload,'$.qualification_decision',?1) WHERE plan_id=?2 AND applied=0 AND json_extract(payload,'$.graph_version')=?3",
                    rusqlite::params![d.id,target.id,target.graph_version]))?;
            }
            d.publications.insert(key.clone(), selected.clone());
            Self::persist_publication(&tx, &d, &mut owner)?;
            sql(tx.commit())?;
        }
        let expected_version = selected.base_version
            + u64::from(!selected.previous_steps.contains(&selected.edit.append_step));
        if target.graph_version != expected_version
            || selected.graph_digest.as_ref() != Some(&digest(&target.graph))
        {
            let mut fresh = self.prepare_target(&owner, &selected.edit, &d.request)?;
            fresh.retained_version = selected.retained_version;
            return self.request_publication_review(d, owner, key, fresh);
        }
        let root = self.root.clone();
        self.project_selected(&root, Some(&target.id))?;
        let reference = format!("refs/heads/{}", target.reference_branch);
        let sha = crate::git::resolve_ref(&root, &reference)
            .ok_or_else(|| error("Qualification reference disappeared"))?;
        let blob = super::projection_git::blob(&root, &sha, &target.source)?
            .ok_or_else(|| error("Published qualification PRD is missing"))?;
        let graph: Value = serde_json::from_slice(&blob).map_err(|e| error(e.to_string()))?;
        if selected.graph_digest.as_ref() != Some(&digest(&graph)) {
            // An intervening approved graph revision must be reviewed on its own terms.
            let mut fresh = self.prepare_target(&owner, &selected.edit, &d.request)?;
            fresh.retained_version = selected.retained_version;
            return self.request_publication_review(d, owner, key, fresh);
        }
        let commit = super::projection_git::PublishedPrd::for_plan(self, &target)?
            .map(|publication| publication.commit().to_owned())
            .unwrap_or_else(|| sha.clone());
        if !crate::git::merge_base_is_ancestor(&root, &commit, &sha)?
            || super::projection_git::blob(&root, &commit, &target.source)?.as_deref()
                != Some(&blob)
        {
            return Err(error(format!(
                "Qualification commit {commit} is not the published revision of {}",
                target.source
            )));
        }
        d.publications.get_mut(&key).unwrap().git_commit = Some(commit);
        d.publication_error = None;
        d.status = "resolved".into();
        let tx = sql(self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate))?;
        Self::supersede_in_transaction(&tx, &d, &mut owner)?;
        Self::persist_publication(&tx, &d, &mut owner)?;
        sql(tx.commit())
    }
}
