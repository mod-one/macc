//! An operator may move an outstanding qualification to a later PRD after a
//! manual integration. Both contracts and the old intervention change together.
use super::{graph, store::*, *};
use crate::{prd_queue, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

struct Transfer {
    challenge: Value,
    source_graph: Value,
    target: Plan,
    target_graph: Value,
    decision: Decision,
}

fn criteria_change(before: &Value, after: &Value) -> Option<(String, Vec<String>, Vec<String>)> {
    let mut restored = after.clone();
    let mut change = None;
    for (old, new) in before["tasks"]
        .as_array()?
        .iter()
        .zip(restored["tasks"].as_array_mut()?)
    {
        if old == new {
            continue;
        }
        if change.is_some() {
            return None;
        }
        let old_list: Vec<String> =
            serde_json::from_value(old["acceptance_criteria"].clone()).ok()?;
        let new_list: Vec<String> =
            serde_json::from_value(new["acceptance_criteria"].clone()).ok()?;
        if old_list == new_list
            || new_list.is_empty()
            || new_list.iter().any(|s| s.trim().is_empty())
        {
            return None;
        }
        new["acceptance_criteria"] = old["acceptance_criteria"].clone();
        change = Some((old["id"].as_str()?.to_owned(), old_list, new_list));
    }
    (restored == *before).then_some(change).flatten()
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output =
        crate::git::run_git_output_mapped(root, args, "inspect PRD qualification history")?;
    if !output.status.success() {
        return Err(error(String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(output.stdout)
}

fn approved_graph(root: &Path, reference: &str, entry: &prd_queue::Entry) -> Result<Value> {
    let history = git(
        root,
        &["log", "-128", "--format=%H", reference, "--", &entry.path],
    )?;
    for rev in String::from_utf8_lossy(&history).lines() {
        let bytes = git(root, &["show", &format!("{rev}:{}", entry.path)])?;
        if format!("{:x}", Sha256::digest(&bytes)) == entry.fingerprint {
            return serde_json::from_slice(&bytes).map_err(|e| error(e.to_string()));
        }
    }
    Err(error(format!(
        "Cannot verify the approved contents of {} against queue history",
        entry.path
    )))
}

fn validated_graph(root: &Path, entry: &prd_queue::Entry) -> Result<Value> {
    let path = graph::projection_path(root, &entry.path)?;
    let bytes = prd_queue::read(&path)?;
    if format!("{:x}", Sha256::digest(&bytes)) != entry.fingerprint {
        return Err(error("PRD changed during inspection"));
    }
    let text = std::str::from_utf8(&bytes).map_err(|e| error(e.to_string()))?;
    let validation = crate::prd_generation::validation::validate_prd_content(text, &path);
    if !validation.ok {
        return Err(error(validation.errors.join("; ")));
    }
    serde_json::from_slice(&bytes).map_err(|e| error(e.to_string()))
}

impl Store {
    fn qualification_transfer(&self, plan: &Plan) -> Result<Option<Transfer>> {
        if plan.projected_version != plan.graph_version {
            return Ok(None);
        }
        let disk = self.projection_diff(&self.root, plan)?;
        let Some((source_id, before, after)) = criteria_change(&plan.graph, &disk["actual"]) else {
            return Ok(None);
        };
        if before.len() != after.len()
            || before.iter().zip(&after).filter(|(a, b)| a != b).count() != 1
        {
            return Ok(None);
        }
        let registry = self.scoped_registry(plan, &registry(&self.root)?);
        if !registry.find_task(&source_id).is_some_and(|t| {
            t.state == "blocked"
                && !t.is_human_approval_gate()
                && !t
                    .task_runtime
                    .pid
                    .is_some_and(crate::coordinator::helpers::is_pid_running)
        }) {
            return Ok(None);
        }
        let Some(revision) = crate::git::latest_commit_with_task_trailer(
            &self.root,
            &plan.reference_branch,
            &source_id,
        )?
        else {
            return Ok(None);
        };
        let body = git(&self.root, &["show", "-s", "--format=%B", &revision])?;
        let tags = crate::commit_message::parse(&String::from_utf8_lossy(&body)).tags;
        if crate::commit_completion::task_id(&String::from_utf8_lossy(&body)).as_ref()
            != Some(&source_id)
            || tags.get("task") != Some(&source_id)
            || tags.get("phase").map(String::as_str) != Some("dev")
            || tags.contains_key("merge")
        {
            return Ok(None);
        }
        let messages = git(
            &self.root,
            &[
                "log",
                "--format=%B%x00",
                "--fixed-strings",
                &format!("--grep=[macc:task {source_id}]"),
                &plan.reference_branch,
            ],
        )?;
        if String::from_utf8_lossy(&messages).split('\0').any(|body| {
            let tags = crate::commit_message::parse(body).tags;
            tags.get("task") == Some(&source_id)
                && ["merge", "validation"]
                    .iter()
                    .any(|key| tags.get(*key).is_some_and(|v| v == "true"))
        }) {
            return Ok(None);
        }
        let mut external = self.decisions(&plan.id)?.into_iter().filter(|d| {
            d.request.task_id == source_id
                && d.status == "blocked_external"
                && d.request.intervention.is_some()
        });
        let Some(decision) = external.next() else {
            return Ok(None);
        };
        if external.next().is_some()
            || decision.request.kind != "intervention"
            || decision.request.scope != "task"
            || decision
                .request
                .affected_tasks
                .iter()
                .any(|id| id != &source_id)
        {
            return Ok(None);
        }
        let config =
            crate::load_canonical_config(&crate::ProjectPaths::from_root(&self.root).config_path)?;
        let Some(config) = config.automation.coordinator else {
            return Ok(None);
        };
        if !config.decisions.as_ref().is_some_and(|p| p.enabled) {
            return Ok(None);
        }
        let queue = prd_queue::load(&self.root)?;
        if queue
            .entries
            .get(queue.next)
            .is_none_or(|e| e.path != plan.source)
            || crate::config::CoordinatorConfigResolved::resolve(Some(&config)).reference_branch
                != plan.reference_branch
        {
            return Ok(None);
        }
        let entries = prd_queue::validate(&self.root, &config.prd_files)?;
        if entries.len() != queue.entries.len()
            || entries
                .iter()
                .zip(&queue.entries)
                .any(|(a, b)| a.path != b.path || a.task_ids != b.task_ids)
        {
            return Ok(None);
        }
        let changes: Vec<_> = entries
            .iter()
            .zip(&queue.entries)
            .enumerate()
            .filter(|(_, (a, b))| a != b)
            .collect();
        let [(current, (source, _)), (later, (target, original))] = changes.as_slice() else {
            return Ok(None);
        };
        if *current != queue.next || later <= current || queue.delivered_at(*later) {
            return Ok(None);
        }
        let source_graph = validated_graph(&self.root, source)?;
        if source_graph != disk["actual"] {
            return Err(error("Source PRD changed during inspection"));
        }
        let target_graph = validated_graph(&self.root, target)?;
        let old = approved_graph(&self.root, &plan.reference_branch, original)?;
        let Some((target_id, old_list, new_list)) = criteria_change(&old, &target_graph) else {
            return Ok(None);
        };
        if !new_list.starts_with(&old_list)
            || new_list[old_list.len()..]
                .iter()
                .any(|s| old_list.contains(s))
            || !after.iter().filter(|s| !before.contains(s)).any(|s| {
                s.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
                    .any(|word| word == target_id)
            })
        {
            return Ok(None);
        }
        if crate::git::latest_commit_with_task_trailer(
            &self.root,
            &plan.reference_branch,
            &target_id,
        )?
        .is_some()
            || registry.find_task(&target_id).is_some()
        {
            return Ok(None);
        }
        let known = self
            .plans()?
            .into_iter()
            .find(|p| p.source == target.path && p.reference_branch == plan.reference_branch);
        if known
            .as_ref()
            .is_some_and(|p| p.graph != old || p.projected_version != p.graph_version)
        {
            return Ok(None);
        }
        let earlier = entries[..*later]
            .iter()
            .flat_map(|e| e.task_ids.iter().cloned())
            .collect();
        graph::validate(&target_graph, &earlier)?;
        graph::validate(&source_graph, &registry.external_merged_task_ids)?;
        let challenge = mutation_challenge(
            "qualification.defer",
            json!({
                "project": plan.project_id,"plan":plan.id,"version":plan.graph_version,"branch":plan.reference_branch,
                "integrated_commit":revision,"source":source.path,"task":source_id,"approved_criteria":before,"proposed_criteria":after,
                "target":target.path,"target_task":target_id,"added_criteria":&new_list[old_list.len()..],
                "decision":decision.id,"decision_version":decision.version,"question":decision.request.question,
                "queue_before":digest(&queue),"queue_after":digest(&entries),"target_plan":known.as_ref().map(|p|(&p.id,p.graph_version)),
            }),
            &policy(&self.root)?,
        );
        let target = known.unwrap_or_else(|| Plan {
            id: uuid::Uuid::new_v4().to_string(),
            project_id: plan.project_id.clone(),
            source: target.path.clone(),
            reference_branch: plan.reference_branch.clone(),
            graph_version: 1,
            projected_version: 1,
            decision_epoch: 0,
            source_digest: digest(&old),
            graph: old,
        });
        Ok(Some(Transfer {
            challenge,
            source_graph,
            target,
            target_graph,
            decision,
        }))
    }

    pub fn qualification_preview(&self, plan: &Plan) -> Result<Option<Value>> {
        Ok(self.qualification_transfer(plan)?.map(|t| t.challenge))
    }

    pub fn confirm_qualification_transfer(
        &mut self,
        id: &str,
        token: &str,
        actor: &str,
        proof: Option<&Attestation>,
    ) -> Result<(String, String)> {
        let _queue_lock = crate::fs_lock::AdvisoryLock::acquire(
            &self.root.join(".macc/state/prd-queue.lock"),
            std::time::Duration::from_secs(5),
            "qualification deferral",
        )?;
        let _lock = self.mutation_lock()?;
        let mut source = self.plan(id)?;
        let Some(Transfer {
            challenge,
            source_graph,
            mut target,
            target_graph,
            mut decision,
        }) = self.qualification_transfer(&source)?
        else {
            return Err(error(
                "Deferral no longer applies. Preview the current files.",
            ));
        };
        if digest(&challenge) != token {
            return Err(error("Deferral preview expired. Review both PRDs again."));
        }
        let actor = secure::mutation_authority(
            &self.root,
            "qualification.defer",
            &challenge,
            actor,
            proof,
            &policy(&self.root)?,
        )?;
        let source_patch = self.edit_patch(&source, &source_graph, source.graph_version, &actor)?;
        let target_patch = self.edit_patch(&target, &target_graph, target.graph_version, &actor)?;
        let tx = sql(self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
        let current = |sql_text: &str, id: &str| {
            sql(tx.query_row(sql_text, [id], |row| row.get::<_, String>(0)))
        };
        let plan_payload = "SELECT payload FROM plans WHERE id=?1";
        if decode::<Plan>(&current(plan_payload, &source.id)?)? != source
            || decode::<Decision>(&current(
                "SELECT payload FROM requests WHERE id=?1",
                &decision.id,
            )?)? != decision
            || (!challenge["subject"]["target_plan"].is_null()
                && decode::<Plan>(&current(plan_payload, &target.id)?)? != target)
        {
            return Err(error(
                "A contract or decision changed concurrently. Preview again.",
            ));
        }
        if challenge["subject"]["target_plan"].is_null() {
            let key = digest(&json!([
                self.project_id,
                target.source,
                target.reference_branch
            ]));
            sql(tx.execute(
                "INSERT INTO plans VALUES(?1,?2,?3)",
                rusqlite::params![target.id, key, encode(&target)?],
            ))?;
            event(&tx, &target.id, "plan.imported", &target)?;
        }
        decision.status = "superseded".into();
        decision.version += 1;
        source.decision_epoch += 1;
        sql(tx.execute(
            "UPDATE requests SET payload=?2 WHERE id=?1",
            rusqlite::params![decision.id, encode(&decision)?],
        ))?;
        let audit = json!({"actor":actor,"challenge":challenge,"attestation":proof,"decision":decision,"qualification":"deferred_unverified","target_plan":target.id});
        event(&tx, &source.id, "decision.superseded", &audit)?;
        event(&tx, &target.id, "qualification.deferred", &audit)?;
        graph::commit_graph(&tx, &mut source, &source_patch, source_graph, &actor)?;
        graph::commit_graph(&tx, &mut target, &target_patch, target_graph, &actor)?;
        sql(tx.commit())?;
        let root = self.root.clone();
        for plan in [&source.id, &target.id] {
            self.project_selected(&root,Some(plan)).map_err(|e| error(format!("Deferral recorded. Publication pending: {e}. Run macc decisions recover, then macc coordinator resume.")))?;
        }
        Ok((source.id, target.id))
    }
}
