//! Pin the first resumed invocation to the source actually installed in its worker.
use super::{store::*, *};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;

pub const REPAIR_HANDOFF_CODE: &str = "DM_REPAIR_HANDOFF";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RepairBinding {
    pub candidate: String,
    pub revision: String,
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrated: Option<IntegratedRepair>,
}

/// The published source remains immutable. These are the reviewed worker
/// layers after merging that source, never replacement publication authority.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct IntegratedRepair {
    pub reference: String,
    pub index: String,
    pub content: String,
}

fn is_oid(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

impl RepairBinding {
    pub fn from_task(task: &crate::coordinator::model::Task) -> crate::Result<Option<Self>> {
        task.task_runtime
            .extra
            .get(crate::coordinator::repair_handoff::CANDIDATE_KEY)
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| error(format!("Invalid verified repair binding: {e}")))
    }

    pub fn verify_files(&self, repo: &Path, revision: &str) -> crate::Result<()> {
        if self.paths.is_empty() || !is_oid(&self.revision) {
            return Err(error("Invalid repair candidate or worker revision"));
        }
        self.compare(repo, &self.candidate, revision)
    }

    fn compare(&self, repo: &Path, expected: &str, revision: &str) -> crate::Result<()> {
        if !is_oid(expected) {
            return Err(error("Invalid repair tree"));
        }
        let mut args = vec![
            "--literal-pathspecs",
            "diff",
            "--quiet",
            expected,
            revision,
            "--",
        ];
        args.extend(self.paths.iter().map(String::as_str));
        let out =
            crate::git::run_git_output_mapped(repo, &args, "verify integrated candidate paths")?;
        if !out.status.success() {
            return Err(error(format!(
                "{REPAIR_HANDOFF_CODE}: verified files of {} differ at {revision} in {}",
                self.candidate,
                repo.display()
            )));
        }
        Ok(())
    }

    pub fn verify_worker(&self, worker: &Path) -> crate::Result<()> {
        if crate::git::head_commit(worker)? != self.revision {
            return Err(error(format!("{REPAIR_HANDOFF_CODE}: DM_STALE: retained worker revision differs from the verified repair handoff")));
        }
        if let Some(result) = &self.integrated {
            for (base, tip) in [
                (&self.candidate, &result.reference),
                (&result.reference, &self.revision),
            ] {
                if !is_oid(base)
                    || !is_oid(tip)
                    || !crate::git::run_git_output_mapped(
                        worker,
                        &["merge-base", "--is-ancestor", base, tip],
                        "verify published repair ancestry",
                    )?
                    .status
                    .success()
                {
                    return Err(error(format!(
                        "{REPAIR_HANDOFF_CODE}: published repair ancestry changed"
                    )));
                }
            }
            self.verify_files(worker, &result.reference)?;
            let index = crate::coordinator::repair_handoff::git(worker, &["write-tree"])?;
            self.compare(worker, &result.index, &index)?;
            return self.compare(
                worker,
                &result.content,
                &crate::git::worktree_content_tree(worker)?,
            );
        }
        self.verify_files(worker, "HEAD")?;
        self.verify_files(worker, &crate::git::worktree_content_tree(worker)?)
    }
}

impl Store {
    pub(super) fn repair_binding(
        &self,
        plan: &Plan,
        task: Option<&crate::coordinator::model::Task>,
        attempt: &str,
        phase: &str,
    ) -> crate::Result<Option<RepairBinding>> {
        if let Some(binding) = task.map(RepairBinding::from_task).transpose()?.flatten() {
            return Ok(Some(binding));
        }
        // Completion clears the scheduler marker, but historical attempts retain their binding.
        use rusqlite::OptionalExtension;
        let prior: Option<String> = sql(self.db.query_row(
            "SELECT json_extract(payload,'$.repair') FROM contexts WHERE plan_id=?1 AND attempt_id=?2 AND phase=?3",
            rusqlite::params![plan.id, attempt, phase], |row| row.get(0),
        ).optional())?.flatten();
        prior.as_deref().map(decode).transpose()
    }

    pub fn acknowledge_repair_start(
        &mut self,
        plan: &str,
        attempt: &str,
        phase: &str,
        digest: &str,
    ) -> crate::Result<()> {
        let _lock = self.mutation_lock()?;
        let context = self.read_context(plan, attempt, phase)?;
        let repair = context
            .repair
            .as_ref()
            .ok_or_else(|| error("This attempt has no verified repair handoff"))?;
        let current = self.plan(plan)?;
        let fresh = self.context(
            &current,
            &context.task_id,
            attempt,
            phase,
            &policy(&self.root)?,
        )?;
        if context.context_digest != digest || fresh.context_digest != digest {
            return Err(error(
                "DM_STALE: repair acknowledgement names an obsolete context",
            ));
        }
        let registry = registry_for_plan(&self.root, &current)?;
        let worker = registry
            .find_task(&context.task_id)
            .and_then(|task| task.worktree_path())
            .ok_or_else(|| error("No retained worker for this repair context"))?;
        repair.verify_worker(Path::new(worker))?;
        let tx = sql(self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
        let raw: String = sql(tx.query_row(
            "SELECT receipt FROM contexts WHERE plan_id=?1 AND attempt_id=?2 AND phase=?3",
            rusqlite::params![plan, attempt, phase],
            |r| r.get(0),
        ))?;
        let mut receipt: ContextReceipt = decode(&raw)?;
        if receipt.context_digest != digest || receipt.completion_status != "issued" {
            return Err(error(
                "Repair context was not delivered to this active attempt",
            ));
        }
        if receipt.repair_ack_at.is_none() {
            if receipt.repair_start_tree.as_deref()
                != Some(crate::git::worktree_content_tree(Path::new(worker))?.as_str())
            {
                return Err(error(
                    "DM_STALE: worker content changed before acknowledging the verified repair",
                ));
            }
            receipt.repair_ack_at = Some(now());
            sql(tx.execute(
                "UPDATE contexts SET receipt=?4 WHERE plan_id=?1 AND attempt_id=?2 AND phase=?3",
                rusqlite::params![plan, attempt, phase, encode(&receipt)?],
            ))?;
            event(
                &tx,
                plan,
                "task.repair.start_acknowledged",
                &json!({"task":context.task_id,"attempt":attempt,"phase":phase,"context":digest,"revision":repair.revision,"candidate":repair.candidate}),
            )?;
        }
        sql(tx.commit())
    }
}
