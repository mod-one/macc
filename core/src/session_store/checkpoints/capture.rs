//! Invocation evidence uses the same task and worker reservations as recovery.
//! No session authority guard, SQLite writer or read snapshot spans scan().
use super::*;
use crate::coordinator::decisions;
use crate::session_store::leases;
use rusqlite::Connection;

type Version = (String, String, String);

fn version(db: &Connection, project: &str, identity: &Value) -> Result<Option<Version>> {
    sql(db.query_row(
        "SELECT id,content_sha256,validation_state FROM task_checkpoints
         WHERE project_id=?1 AND task_id=?2 AND role=?3 ORDER BY created_at DESC,rowid DESC LIMIT 1",
        params![project,identity["task_id"].as_str(),identity["role"].as_str()],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).optional())
}

// Do not treat a heartbeat or an unrelated registry update as a new owner.
fn attempt(root: &Path, task: &str) -> Result<Option<Value>> {
    Ok(recovery::registry(root)?.find_task(task).map(assignment))
}

pub(in crate::session_store) fn assignment(t: &crate::coordinator::model::Task) -> Value {
    let rt = &t.task_runtime;
    json!({"run":rt.run_id,"epoch":rt.coordinator_epoch,"claim":rt.claim_id,
           "phase":rt.current_phase,"worker":t.worktree_path(),"branch":t.branch()})
}

impl Scanned {
    pub(in crate::session_store) fn assignment(&self) -> Option<&Value> {
        self.reserved.attempt.as_ref()
    }
}

pub(in crate::session_store) struct Reserved {
    _slots: reservation::Capture,
    authority: Authority,
    request: ContextRequest,
    version: Option<Version>,
    attempt: Option<Value>,
    repair: Option<merge_repair::MergeRepair>,
    key: Option<LeaseKey>,
    binding: Option<Value>,
    policy: SessionPolicy,
}

pub(in crate::session_store) struct Scanned {
    reserved: Reserved,
    stamp: String,
    pub(in crate::session_store) checkpoint: Checkpoint,
}

fn finish_identity(db: &Connection, key: &LeaseKey) -> Result<Value> {
    leases::verify(db, key)?;
    let raw: String = sql(db.query_row(
        "SELECT identity_json FROM logical_sessions WHERE id=?1 AND status='active'",
        [&key.session_id],
        |r| r.get(0),
    ))?;
    json(raw.as_bytes())
}

impl Reserved {
    pub(super) fn finish(root: &Path, request: &FinishRequest) -> Result<Self> {
        let _guard = leases::lease_lock(root, &request.key)?;
        let (db, a) = db::active(root)?;
        let context = ContextRequest {
            identity: finish_identity(&db, &request.key)?,
            phase: request.phase.clone(),
        };
        Self::begin(root, &db, a, context, Some(request.key.clone()))
    }

    /// Caller holds project authority. Reservations are always nonblocking.
    pub(super) fn begin(
        root: &Path,
        db: &Connection,
        authority: Authority,
        request: ContextRequest,
        key: Option<LeaseKey>,
    ) -> Result<Self> {
        let identity = &request.identity;
        leases::validate_import_identity(root, identity)?;
        let task = identity["task_id"].as_str().unwrap_or_default();
        let worker = Path::new(identity["execution_root"].as_str().unwrap_or_default());
        let mut slots = reservation::Capture::start(root, task)?;
        let binding = if let Some(key) = &key {
            slots.reserve_owned(root, worker)?;
            leases::decision_pin(db, &key.session_id, key.generation)?
        } else {
            leases::capture_idle(db, &worker.to_string_lossy(), Some(task))?;
            slots.reserve(root, db, worker)?;
            decisions::checkpoint_binding(root, task)?
        };
        let repair = if identity["role"] == "merge_fix" && request.phase == "merge" {
            let repair = merge_repair::load(root, worker, task)?;
            slots.reserve(root, db, &repair.source_worktree)?;
            Some(repair)
        } else {
            None
        };
        Ok(Self {
            _slots: slots,
            version: version(db, &authority.project_id, identity)?,
            attempt: attempt(root, task)?,
            repair,
            authority,
            request,
            key,
            binding,
            policy: policy::load(root)?,
        })
    }

    fn stamp(
        &self,
        root: &Path,
        publication: Option<&mut authority_lock::Publication>,
    ) -> Result<String> {
        let v = &self.request.identity;
        let worker = Path::new(v["execution_root"].as_str().unwrap_or_default());
        let task = v["task_id"].as_str().unwrap_or_default();
        git_state::verify_repository(root, worker)?;
        let source = self
            .repair
            .as_ref()
            .map_or(worker, |r| r.source_worktree.as_path());
        let prd = git_state::worker_prd(source)?;
        let references = git_state::reference_stamp(source, task, [&prd])?;
        let parent =
            if self.key.is_some() && self.request.phase == "fix" && v["role"] == "performer" {
                worker_merge::resolved_parent(root, worker, task)?
            } else {
                None
            };
        let git = git_state::stamp(
            worker,
            self.repair.is_some() || parent.is_some(),
            publication,
        )?;
        let mut metadata = Vec::new();
        git_state::file_identity(&worker.join(".macc/worktree.json"), &mut metadata)?;
        if self.repair.is_some() {
            let path = git_state::text(
                worker,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path",
                    "MERGE_HEAD",
                ],
            )?;
            git_state::file_identity(Path::new(&path), &mut metadata)?;
        }
        let branch = crate::coordinator::approval::reference_branch(root);
        let reference = git_state::text(
            root,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                &format!("refs/heads/{branch}"),
            ],
        )?;
        Ok(digest(
            json!([
                git,
                references,
                parent,
                metadata,
                branch,
                reference,
                digest(prd.to_string().as_bytes())
            ])
            .to_string()
            .as_bytes(),
        ))
    }

    pub(in crate::session_store) fn scan(self, root: &Path, reason: &str) -> Result<Scanned> {
        let stamp = self.stamp(root, None)?;
        let checkpoint = make_with_binding(
            root,
            &self.authority,
            &self.request,
            reason,
            self.binding.clone(),
        )?;
        Ok(Scanned {
            reserved: self,
            stamp,
            checkpoint,
        })
    }
}

impl Scanned {
    /// Reopen the active authority and fence the exact attempt again. Keep self
    /// alive until commit. A renewed lease is fine, a released one is not.
    pub(in crate::session_store) fn verify(
        &self,
        root: &Path,
        db: &Connection,
        a: &Authority,
        policy: &SessionPolicy,
        publication: &mut authority_lock::Publication,
    ) -> Result<Option<Value>> {
        let r = &self.reserved;
        let identity = &r.request.identity;
        let c = &self.checkpoint;
        leases::validate_import_identity(root, identity)?;
        if a.project_id != r.authority.project_id
            || a.project_root != r.authority.project_root
            || policy != &r.policy
            || !ready(db)?
            || version(db, &a.project_id, identity)? != r.version
            || attempt(root, &c.task_id)? != r.attempt
        {
            return Err(error(
                "Checkpoint authority, policy, attempt or active checkpoint changed during capture",
            ));
        }
        if let Some(repair) = &r.repair {
            lifecycle::idle(db, &repair.source_worktree.to_string_lossy())?;
            if merge_repair::load(root, Path::new(&c.worktree), &c.task_id)? != *repair {
                return Err(error(
                    "Merge repair inputs changed during checkpoint capture",
                ));
            }
        }
        if r.stamp(root, Some(publication))? != self.stamp {
            return Err(error("Checkpoint source, Git reference, index or files changed during capture; retry with fresh evidence"));
        }
        if let Some(key) = &r.key {
            if finish_identity(db, key)? != *identity
                || leases::decision_pin(db, &key.session_id, key.generation)? != r.binding
            {
                return Err(error(
                    "Invocation identity or decision pin changed during checkpoint capture",
                ));
            }
        } else {
            leases::capture_idle(db, &c.worktree, Some(&c.task_id))?;
            let binding = decisions::checkpoint_binding(root, &c.task_id)?;
            if !decisions::compatible_checkpoint_binding(&r.binding, &binding) {
                return Err(error(format!(
                    "{}: decision binding changed during checkpoint capture",
                    recovery::CODE
                )));
            }
            return Ok(binding);
        }
        Ok(r.binding.clone())
    }
}

pub(in crate::session_store) fn acquisition(
    root: &Path,
    request: &AcquireRequest,
) -> Result<Option<Scanned>> {
    let Some(id) = &request.checkpoint_id else {
        return Ok(None);
    };
    let reserved = {
        let _guard = authority_lock::checkpoint_lock(root, "session-acquire-reserve")?;
        let (db, a) = db::active(root)?;
        // A lost-response retry must reach the normal request/owner checks
        // without attempting to reserve its already leased worktree.
        if sql(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_requests WHERE request_id=?1)",
            [&request.request_id],
            |r| r.get::<_, bool>(0),
        ))? {
            return Ok(None);
        }
        if !ready(&db)? {
            return Err(error("Checkpoint schema upgrade required"));
        }
        let c = load(&db, id)?;
        let context = ContextRequest {
            identity: request.identity.clone(),
            phase: c.phase,
        };
        let reserved = Reserved::begin(root, &db, a, context, None)?;
        if !matches!(&reserved.version, Some((latest, _, state)) if latest == id && state == "verified")
        {
            return Err(error(
                "Checkpoint requires reconciliation or has been superseded",
            ));
        }
        reserved
    };
    reserved.scan(root, "acquire").map(Some)
}

#[cfg(test)]
mod tests;
