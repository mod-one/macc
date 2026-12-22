//! One bounded, proposal-only response reconciliation per supervisor cycle.
mod model_retry;
mod receipt;
#[cfg(test)]
mod tests;

use super::{io, report::write_json, tool::Agent, workspace};
use macc_core::{
    coordinator::decisions::{
        self as dm, Store, SupervisorResponseContext, SupervisorResponseProposal,
    },
    supervisor::SupervisorConfig,
    MaccError, ProjectPaths, Result,
};
use serde_json::json;
use std::{io::Read, path::Path};

const RESPONSE: &str = ".macc/supervisor-response.json";

pub(super) fn owner() -> String {
    dm::supervisor_response_owner()
}

pub(super) async fn process_one(paths: &ProjectPaths, owner: &str) -> Result<bool> {
    if !dm::policy(&paths.root)?.enabled {
        return Ok(false);
    }
    let Some(_lock) = macc_core::fs_lock::AdvisoryLock::try_acquire(
        &paths.root.join(".macc/state/supervisor-intervention.lock"),
        "supervisor response reconciliation",
    )?
    else {
        return Ok(false);
    };
    let mut store = Store::open(&paths.root)?;
    let recovered = store.recover_legacy_supervisor_responses()?;
    if recovered > 0 {
        tracing::info!(
            recovered,
            "Legacy operator responses queued for supervised reconciliation"
        );
    }
    // Discover repaired/new configured sources even when no response job is queued.
    store.refresh_project_instructions()?;
    store.reconcile_supervisor_responses()?;
    let now = chrono::Utc::now().timestamp();
    let jobs = store.supervisor_responses()?;
    let pending = jobs
        .iter()
        .any(|job| dm::supervisor_response_reclaimable(job, now));
    if !pending && !jobs.iter().any(|job| job.status == "failed") {
        return Ok(false);
    }
    let canonical = macc_core::load_canonical_config(&paths.config_path)?;
    let config = canonical.automation.supervisor.clone().unwrap_or_default();
    // Do not probe a provider every watchdog cycle for an unchanged failure.
    let retry = if pending {
        None
    } else {
        let primary = Agent::resolve(&paths.root, &canonical, &config)?;
        let Some(job) = jobs
            .iter()
            .find(|job| model_retry::corrected(paths, job, &primary))
        else {
            return Ok(false);
        };
        Some((job, primary))
    };
    if !dm::policy(&paths.root)?.enabled {
        return Ok(false);
    }
    // A cooling-down tool falls back to the next enabled one; with none
    // available the job stays queued until the earliest is back.
    let agent = match super::tool_pool::select(paths, &canonical, &config)? {
        super::tool_pool::Selection::Available(agent) => *agent,
        super::tool_pool::Selection::Unavailable { .. } => return Ok(false),
    };
    if let Some((job, primary)) = retry {
        if agent.id != primary.id
            || agent.model != primary.model
            || !store.requeue_model_rejection(job)?
        {
            return Ok(false);
        }
        tracing::info!(job_id=%job.id,tool=%agent.id,model=%agent.model,"Requeued operator response after model correction");
    }
    let Some(context) = store.claim_supervisor_response(owner)? else {
        return Ok(false);
    };
    drop(store); // No decision-store handle or transaction across the AI invocation.
    let id = &context.job.id;
    let dir = paths
        .root
        .join(".macc/log/supervisor/responses")
        .join(super::report::slug(id))
        .join(uuid::Uuid::new_v4().to_string());
    let result = process_claimed(paths, &config, &agent, &context, owner, &dir).await;
    match result {
        Ok(()) => {
            write_json(
                &dir.join("result.json"),
                &json!({"job_id":id,"status":"proposal_recorded","owner":owner}),
            )?;
        }
        Err(error) => {
            let mut detail = error.to_string();
            let deferred = match super::tool_pool::record_failure(
                paths,
                &canonical,
                &agent.id,
                &agent.model,
                &dir,
            ) {
                Ok(quota) => quota.is_some(),
                Err(quota_error) => {
                    detail.push_str(&format!("; cooldown persistence failed: {quota_error}"));
                    true
                }
            };
            // The core owns retries, authorization and stale-version handling.
            let mut store = Store::open(&paths.root)?;
            let status = if deferred {
                store.defer_supervisor_response(id, owner, &detail)?;
                "queued"
            } else {
                store.fail_supervisor_response(id, owner, &detail)?;
                "failed"
            };
            write_json(
                &dir.join("result.json"),
                &json!({"job_id":id,"status":status,"owner":owner,"detail":detail}),
            )?;
            tracing::warn!(job_id=%id, %detail, "Supervisor response retained without applying unverified effects");
        }
    }
    Ok(true)
}

async fn process_claimed(
    paths: &ProjectPaths,
    config: &SupervisorConfig,
    agent: &Agent,
    context: &SupervisorResponseContext,
    owner: &str,
    dir: &Path,
) -> Result<()> {
    let now = chrono::Utc::now().to_rfc3339();
    let mut activity = macc_core::supervisor::live::response_activity::ResponseActivity {
        job_id: context.job.id.clone(),
        attempt: context.job.attempts,
        owner: owner.to_owned(),
        supervisor: macc_core::supervisor::live::response_activity::SupervisorObservation::current(
            &paths.root,
        )?,
        phase: "preparing".into(),
        started_at: now.clone(),
        phase_started_at: now,
        tool: agent.id.clone(),
        model: agent.model.clone(),
        effort: agent.effort.clone(),
        log_dir: dir.to_owned(),
        worktree: None,
    };
    activity.write(&paths.root)?;
    write_json(
        &dir.join("context.json"),
        &serde_json::to_value(context).map_err(|e| MaccError::Validation(e.to_string()))?,
    )?;
    let policy = dm::policy(&paths.root)?;
    let prompt = prompt(context, policy.max_context_bytes)?;
    let prompt_digest = dm::evidence_digest(prompt.as_bytes());
    // Never use an incident's repair slot or a performer's retained worktree.
    let workspace_id = format!("response-{}-{}", context.job.id, uuid::Uuid::new_v4());
    let canonical = macc_core::load_canonical_config(&paths.config_path)?;
    let target = workspace::target(&paths.root, canonical.automation.coordinator.as_ref())?;
    let cwd = workspace::prepare(
        &paths.root,
        &workspace_id,
        &target,
        config.retain_repair_branches,
    )?;
    activity.worktree = Some(cwd.clone());
    activity.write(&paths.root)?;
    let result = async {
        agent.prepare_settings(&cwd)?;
        // A previous interrupted proposal is not the result of this invocation.
        let response = cwd.join(RESPONSE);
        if response.symlink_metadata().is_ok() {
            return Err(MaccError::Validation(format!(
                "A previous response is retained at {}; inspect it before retrying",
                response.display()
            )));
        }
        let interpretation = interpret(
            agent,
            &cwd,
            dir,
            &prompt,
            &context.digest,
            policy.max_request_bytes,
        )
        .await;
        // A prompt file alone is written before spawn and is not a receipt.
        // Failed/timeout invocations may prove delivery without acknowledging it.
        if receipt::invoked(dir, &prompt)? {
            Store::open(&paths.root)?.record_supervisor_delivery(
                &context.job.id,
                owner,
                &prompt_digest,
            )?;
        } else if interpretation.is_ok() {
            return Err(MaccError::Validation(
                "Supervisor invocation receipt is missing; no effects applied".into(),
            ));
        }
        interpretation
    }
    .await;
    // Keep failed analysis (including oversized output) in its owned slot;
    // do not recursively archive unbounded model-generated files on failure.
    let proposal = match result {
        Ok(proposal) => proposal,
        Err(error) => {
            write_json(
                &dir.join("workspace.json"),
                &json!({"path":cwd,"cleanup":"retained","error":error.to_string()}),
            )?;
            return Err(error);
        }
    };
    activity.phase = "validating".into();
    activity.phase_started_at = chrono::Utc::now().to_rfc3339();
    activity.write(&paths.root)?;
    let cleanup = workspace::finish(
        &paths.root,
        &workspace_id,
        &cwd,
        dir,
        true,
        config.retain_repair_branches,
    );
    write_json(
        &dir.join("workspace.json"),
        &json!({
            "path":cwd,"cleanup":cleanup.as_ref().ok(),
            "error":cleanup.as_ref().err().map(ToString::to_string)
        }),
    )?;
    cleanup?;
    Store::open(&paths.root)?.complete_supervisor_response(&context.job.id, owner, &proposal)
}

fn prompt(context: &impl serde::Serialize, max_bytes: usize) -> Result<String> {
    let exact = serde_json::to_string(context).map_err(|e| MaccError::Validation(e.to_string()))?;
    let prompt = format!("{}\n{exact}\n", include_str!("responses/prompt.md"));
    if prompt.len() > max_bytes {
        return Err(MaccError::Validation(format!(
            "{}: supervisor response prompt needs {} bytes; configured limit is {max_bytes}. No text was truncated and no tool was invoked",
            dm::CONTEXT_BUDGET_CODE, prompt.len()
        )));
    }
    Ok(prompt)
}

async fn interpret(
    agent: &Agent,
    cwd: &Path,
    dir: &Path,
    prompt: &str,
    digest: &str,
    max_bytes: usize,
) -> Result<SupervisorResponseProposal> {
    let before = workspace::snapshot(cwd)?;
    let head = macc_core::git::head_commit(cwd)?;
    let config = optional_bytes(&cwd.join(".macc/macc.yaml"))?;
    let owner = optional_bytes(&cwd.join(".macc/supervisor-owner.json"))?;
    // Agent::run enforces intervention_timeout_seconds, kills its process group
    // on timeout/cancellation and records normalized provider errors.
    let execution = agent.run(cwd, prompt, dir, "response").await;
    let raw = preserve_response(cwd, dir, max_bytes);
    execution?;
    if workspace::snapshot(cwd)? != before
        || macc_core::git::head_commit(cwd)? != head
        || optional_bytes(&cwd.join(".macc/macc.yaml"))? != config
        || optional_bytes(&cwd.join(".macc/supervisor-owner.json"))? != owner
    {
        return Err(MaccError::Validation("Response reconciliation modified source, configuration or workspace ownership; work preserved and no proposal applied".into()));
    }
    let proposal: SupervisorResponseProposal = serde_json::from_slice(&raw?).map_err(|e| {
        MaccError::Validation(format!(
            "Invalid supervisor response: {e}; exact output retained in {}",
            dir.display()
        ))
    })?;
    if proposal.acknowledgement != digest {
        return Err(MaccError::Validation(
            "Supervisor response acknowledged a different context; no effects applied".into(),
        ));
    }
    Ok(proposal)
}

fn optional_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io(path, e)),
    }
}

fn preserve_response(cwd: &Path, dir: &Path, limit: usize) -> Result<Vec<u8>> {
    let path = cwd.join(RESPONSE);
    if !std::fs::symlink_metadata(cwd.join(".macc"))
        .map_err(|e| io(&path, e))?
        .file_type()
        .is_dir()
    {
        return Err(MaccError::Validation(
            "Supervisor response directory must not be a symlink".into(),
        ));
    }
    let meta = std::fs::symlink_metadata(&path).map_err(|e| io(&path, e))?;
    if !meta.file_type().is_file() {
        return Err(MaccError::Validation(
            "Supervisor response must be a regular file, not a symlink or device".into(),
        ));
    }
    let mut bytes = Vec::new();
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(&path).map_err(|e| io(&path, e))?;
    if !file.metadata().map_err(|e| io(&path, e))?.is_file() {
        return Err(MaccError::Validation(
            "Supervisor response changed while opening it".into(),
        ));
    }
    file.take(limit.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| io(&path, e))?;
    let oversized = bytes.len() > limit;
    let file = dir.join(if oversized {
        "response.raw.prefix"
    } else {
        "response.raw"
    });
    macc_core::atomic_write(&ProjectPaths::from_root(cwd), &file, &bytes)?;
    if oversized {
        return Err(MaccError::Validation(format!("Supervisor response exceeds {limit} bytes; bounded prefix retained at {} and original retained in the analysis worktree", file.display())));
    }
    Ok(bytes)
}
