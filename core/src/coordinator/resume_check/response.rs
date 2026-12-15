//! Rebind an answered intervention only under the queue lock, after native
//! response processing, without turning the operator's statement into proof.
use super::{binding, packets, Category, CheckRef, Packet, Proposal};
use crate::{
    config::CoordinatorConfig,
    coordinator::{decisions as dm, model::Task, phase_diagnostics, retained_reconciliation},
    Result,
};
use std::path::Path;

pub(super) fn refresh(root: &Path, prd: &Path, task: &Task) -> Result<Option<Vec<CheckRef>>> {
    let Some(id) = phase_diagnostics::decision_wait_id(task) else {
        return Ok(None);
    };
    let store = dm::Store::open(root)?;
    let d = store.decision(id)?;
    let Some(job) = store.observation_response(&d)? else {
        return Ok(None);
    };
    let Some(intervention) = d.request.intervention.as_ref() else {
        return Ok(None);
    };
    let reference = dm::DecisionRef {
        id: id.into(),
        version: d.version,
    };
    let mut refs = task.task_runtime.resume_checks.clone();
    let mut matched = false;
    for check in &mut refs {
        let mut packet = packets::load(root, check)?;
        let Some(old) = &packet.proposal.decision else {
            continue;
        };
        if old.id != id {
            continue;
        }
        if old.version == d.version && check.category == Category::TechnicalCondition {
            return Ok(None);
        }
        if old.version != d.version
            && Some(old.version)
                != job
                    .original
                    .resolution
                    .as_ref()
                    .and_then(|r| r.answered_version)
        {
            return Err(super::error(
                "Response does not match the recorded decision version",
            ));
        }
        if check.category != Category::TechnicalCondition {
            continue;
        }
        packet.proposal.decision = Some(reference.clone());
        if packet.binding != binding::version(root, prd, task, &packet.proposal)? {
            return Err(super::error(
                "Retained candidate changed since the original verification request",
            ));
        }
        packet.previous_packet = Some(check.id.clone());
        check.id = packets::save(root, &packet)?;
        check.checked_at = None;
        check.last = None;
        check.observation_sha256 = None;
        matched = true;
    }
    if matched {
        return Ok(Some(refs));
    }
    let Some(check) = job.proposal.and_then(|p| p.verification) else {
        return Ok(None);
    };
    // Only replace an individual passive action. Mixed prerequisite sets
    // require a new full diagnosis and must never lose a sibling check.
    if refs.len() > 1
        || refs.first().is_some_and(|r| {
            r.category != Category::ExternalAction || r.criterion != intervention.expected_result
        })
    {
        return Ok(None);
    }
    let proposal = Proposal {
        task_id: task.id.clone(),
        phase: retained_reconciliation::retained_phase(task).to_string(),
        category: Category::TechnicalCondition,
        target: check.target,
        criterion: intervention.expected_result.clone(),
        decision: Some(reference),
        verifier: Some(check.verifier),
    };
    binding::coverage(task, &[&proposal])?;
    let packet = Packet {
        binding: binding::version(root, prd, task, &proposal)?,
        previous_packet: refs.first().map(|r| r.id.clone()),
        script_sha256: proposal
            .verifier
            .as_ref()
            .map(|v| dm::evidence_digest(v.script.as_bytes())),
        proposal,
    };
    Ok(Some(vec![CheckRef {
        id: packets::save(root, &packet)?,
        phase: packet.proposal.phase,
        category: Category::TechnicalCondition,
        criterion: packet.proposal.criterion,
        last: None,
        checked_at: None,
        observation_sha256: None,
    }]))
}

pub fn replay_after_responses(root: &Path, config: Option<&CoordinatorConfig>) -> Result<()> {
    let _queue = crate::fs_lock::AdvisoryLock::acquire(
        &root.join(".macc/state/prd-queue.lock"),
        std::time::Duration::ZERO,
        "replay supervised observations",
    )?;
    let prd = crate::prd_queue::active_path(root, config, None)?;
    super::replay_at_startup(root, &prd, config, &Default::default())
}

// A live coordinator owns its registry. Hand the request to its next sync
// instead of letting the supervisor race a phase completion.
const SIGNAL: &str = ".macc/state/response-replay";
pub fn request_replay(paths: &crate::ProjectPaths) -> Result<()> {
    crate::atomic_write(
        paths,
        &paths.root.join(SIGNAL),
        uuid::Uuid::new_v4().as_bytes(),
    )
}

pub(crate) fn consume_replay(root: &Path, prd: &Path) -> Result<()> {
    let path = root.join(SIGNAL);
    if !path.try_exists().map_err(super::error)? {
        return Ok(());
    }
    let cfg = crate::load_canonical_config(&crate::ProjectPaths::from_root(root).config_path)?;
    let queued = path.with_extension(format!("processing-{}", uuid::Uuid::new_v4()));
    std::fs::rename(&path, &queued).map_err(super::error)?;
    let replay = super::replay_at_startup(
        root,
        prd,
        cfg.automation.coordinator.as_ref(),
        &Default::default(),
    );
    if replay.is_err() {
        request_replay(&crate::ProjectPaths::from_root(root))?;
    }
    std::fs::remove_file(queued).map_err(super::error)?;
    replay
}
