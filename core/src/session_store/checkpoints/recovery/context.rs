//! Resolve the actual retained worker and the authoritative dispatch contract.
use super::*;

pub(super) struct Context {
    pub current: Checkpoint,
    pub detached_worker: bool,
    pub payload: Option<Value>,
    pub binding: Value,
    pub materialization_required: bool,
    /// The published contract of a task with no worker assignment, for
    /// diagnostics only: it is never materialized into an unassigned worker.
    pub published_task: Option<Value>,
}

/// Everything needed to validate a capture without repeating the content scan.
#[derive(Clone, PartialEq)]
pub(super) struct Inputs {
    pub target: std::path::PathBuf,
    pub repair: Option<merge_repair::MergeRepair>,
    payload: Option<Value>,
    detached_worker: bool,
    owner: Value,
    prd_binding: Value,
    published: Option<Value>,
    pub decision_context: Option<Value>,
    local_prd: Option<String>,
    references: String,
}

pub(super) fn inputs(root: &Path, previous: &Checkpoint) -> Result<Inputs> {
    let mut target = Path::new(&previous.worktree).to_path_buf();
    let mut payload = None;
    let mut detached_worker = false;
    let mut owner = Value::Null;
    let mut prd_binding = Value::Null;
    let mut published = None;
    if previous.role != "merge_fix"
        && (root.join(".macc/state/coordinator.sqlite").exists()
            || root
                .join(".macc/automation/task/task_registry.json")
                .exists())
    {
        let paths = crate::ProjectPaths::from_root(root);
        let config = if paths.config_path.exists() {
            crate::load_canonical_config(&paths.config_path)?
        } else {
            crate::config::CanonicalConfig::default()
        };
        let mut args = std::collections::BTreeMap::new();
        if let Some(mode) = config
            .automation
            .coordinator
            .as_ref()
            .and_then(|c| c.storage_mode.as_ref())
        {
            args.insert("storage-mode".into(), mode.clone());
        }
        let value = crate::coordinator::state::coordinator_state_registry_load(root, &args)?;
        let registry = crate::coordinator::model::TaskRegistry::from_value(&value)?;
        if let Some(task) = registry.find_task(&previous.task_id) {
            if task
                .task_runtime
                .pid
                .is_some_and(crate::coordinator::helpers::is_pid_running)
            {
                return Err(error("Checkpoint recovery requires a stopped task worker"));
            }
            maintenance::ensure_undelivered(task)?;
            let detached = task.worktree_path().is_none()
                && crate::coordinator::phase_diagnostics::context_refresh_blocked(task);
            let assignment = task
                .worktree_path()
                .or(detached.then_some(previous.worktree.as_str()));
            if let Some(path) = assignment {
                target = Path::new(path)
                    .canonicalize()
                    .map_err(|e| error(e.to_string()))?;
                let pool = root
                    .join(".macc/worktree")
                    .canonicalize()
                    .map_err(|e| error(e.to_string()))?;
                if target.parent() != Some(pool.as_path()) {
                    return Err(error(
                        "Checkpoint recovery target is outside the managed worker pool",
                    ));
                }
                if detached
                    && registry.tasks.iter().any(|other| {
                        other.id != task.id
                            && other.worktree_path().is_some_and(|p| {
                                root.join(p).canonicalize().is_ok_and(|p| p == target)
                            })
                    })
                {
                    return Err(error("Checkpoint worker is now assigned to another task. Original work preserved."));
                }
                if detached {
                    detached_worker = true;
                }
                let expected_branch = task
                    .branch()
                    .or(detached.then_some(previous.branch.as_str()));
                if expected_branch
                    != Some(
                        git_state::text(&target, &["symbolic-ref", "--short", "HEAD"])?.as_str(),
                    )
                {
                    return Err(error(
                        "Checkpoint recovery worker branch differs from registry ownership",
                    ));
                }
                owner = serde_json::to_value(task).map_err(|e| error(e.to_string()))?;
                let prd = crate::prd_queue::active_path(
                    root,
                    config.automation.coordinator.as_ref(),
                    task.task_runtime
                        .extra
                        .get("checkpoint_prd_file")
                        .and_then(Value::as_str),
                )?;
                let raw = std::fs::read(&prd).map_err(|e| error(e.to_string()))?;
                prd_binding = json!({"path":prd,"sha256":digest(&raw)});
                payload = Some(crate::coordinator::helpers::scoped_prd_for_task(
                    &prd,
                    &previous.task_id,
                )?);
            } else {
                // Unassigned: the worker's worktree.prd.json may predate a
                // published replan. Compare against the published contract so
                // diagnostics name what changed, without touching the worker.
                published = crate::prd_queue::active_path(
                    root,
                    config.automation.coordinator.as_ref(),
                    task.task_runtime
                        .extra
                        .get("checkpoint_prd_file")
                        .and_then(Value::as_str),
                )
                .ok()
                .and_then(|prd| {
                    crate::coordinator::helpers::scoped_prd_for_task(&prd, &previous.task_id).ok()
                });
            }
        }
    }
    git_state::verify_repository(root, &target)?;
    let repair = if previous.role == "merge_fix" && previous.phase == "merge" {
        Some(merge_repair::load(root, &target, &previous.task_id)?)
    } else {
        None
    };
    let source = repair
        .as_ref()
        .map_or(target.as_path(), |r| r.source_worktree.as_path());
    let path = source.join("worktree.prd.json");
    let raw = match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && payload.is_some() => None,
        Err(e) => {
            return Err(error(format!(
                "Mandatory worktree.prd.json unavailable: {e}"
            )))
        }
    };
    let local = raw
        .as_deref()
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok());
    let local_prd = raw.as_deref().map(digest);
    let references = reference_stamp(source, previous, local.as_ref(), payload.as_ref())?;
    Ok(Inputs {
        target,
        repair,
        payload,
        detached_worker,
        owner,
        prd_binding,
        published,
        local_prd,
        decision_context: crate::coordinator::decisions::checkpoint_binding(
            root,
            &previous.task_id,
        )?,
        references,
    })
}

/// Explicit sources (including the worker PRD) can be ignored by Git. Track
/// both sides of a contract transition even when their reference lists differ.
/// Only the full scan decides which projections are mandatory: a superseded
/// contract can legitimately refer to a file removed by the new plan.
fn reference_stamp(
    source: &Path,
    previous: &Checkpoint,
    local: Option<&Value>,
    payload: Option<&Value>,
) -> Result<String> {
    let mut identities = Vec::new();
    git_state::file_identity(&source.join("worktree.prd.json"), &mut identities)?;
    let mut names = std::collections::BTreeSet::new();
    for contract in [local, payload, Some(&previous.mandatory_task)]
        .into_iter()
        .flatten()
    {
        if let Some(task) = contract["tasks"]
            .as_array()
            .and_then(|tasks| tasks.iter().find(|t| t["id"] == previous.task_id))
        {
            names.extend(git_state::reference_names(task));
        }
    }
    for name in names {
        identities.extend(name.as_bytes());
        identities.push(0);
        match git_state::reference_path(source, name) {
            Ok(path) => {
                identities.extend(path.as_os_str().as_encoded_bytes());
                identities.push(0);
                git_state::file_identity(&path, &mut identities)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => identities.push(0),
            Err(e) => return Err(error(format!("Checkpoint source {name}: {e}"))),
        }
    }
    Ok(digest(&identities))
}

pub(super) fn resolve(
    root: &Path,
    previous: &Checkpoint,
    inputs: Inputs,
    allow_transfer: bool,
) -> Result<Context> {
    let Inputs {
        target,
        repair,
        payload,
        detached_worker,
        owner,
        prd_binding,
        published,
        local_prd,
        decision_context,
        ..
    } = inputs;
    let local_prd = local_prd.filter(|_| repair.is_none());
    if detached_worker {
        git_state::task_sources(&target, &previous.task_id)?;
    }
    let git = git_state::snapshot_for(&target, repair.as_ref())?;
    let prior_git = if target == Path::new(&previous.worktree) {
        git.clone()
    } else {
        git_state::snapshot_for(Path::new(&previous.worktree), repair.as_ref())?
    };
    if target != Path::new(&previous.worktree) {
        git_state::verify_repository(root, Path::new(&previous.worktree))?;
        if (!allow_transfer
            && !super::retained::matches(
                Path::new(&previous.worktree),
                &target,
                &prior_git.changed,
            )?)
            || !git_state::descends_from(&target, &prior_git.revision)
        {
            return Err(error(format!("{CODE}: retained work in {} is not integrated into {}; preserve and integrate it before moving the checkpoint",previous.worktree,target.display())));
        }
    }
    let (task, hashes) = if let Some(repair) = &repair {
        merge_repair::sources(repair)?
    } else if let Some(payload) = &payload {
        git_state::task_sources_from(&target, &previous.task_id, payload.clone())?
    } else {
        git_state::task_sources(&target, &previous.task_id)?
    };
    let materialization_required = payload.is_some()
        && git_state::task_sources(&target, &previous.task_id)
            .map(|(_, local_hashes)| local_hashes != hashes)
            .unwrap_or(true);
    let mut current = previous.clone();
    current.worktree = target.display().to_string();
    current.branch = git.branch;
    current.source_revision = git.revision;
    current.worktree_dirty_digest = git.digest;
    current.worktree_content_digest = git.content_digest;
    current.changed_files = git.changed;
    if let Some(validation) = current.validation.as_object_mut() {
        validation.remove("changed_file_inventory");
    }
    current.mandatory_task = task;
    current.source_hashes = hashes;
    current.decision_context = decision_context;
    let published_task = published.and_then(|prd| {
        git_state::task_sources_from(&target, &previous.task_id, prd)
            .ok()
            .map(|(task, _)| task)
    });
    Ok(Context {
        current,
        detached_worker,
        payload,
        materialization_required,
        published_task,
        binding: json!({"owner":owner,"authoritative_prd":prd_binding,"worker_prd_sha256":local_prd,"previous_worker_revision":prior_git.revision,"previous_worker_digest":prior_git.digest}),
    })
}
