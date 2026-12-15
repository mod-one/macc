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
    let Some(reply) = job.proposal else {
        return Ok(None);
    };
    let phase = retained_reconciliation::retained_phase(task);
    if reply.action == dm::SupervisorResponseAction::RequestCorrection && phase != "fix" {
        return Err(super::error(
            "Correction requires a retained fix authorized by a review",
        ));
    }
    let reference = dm::DecisionRef {
        id: id.into(),
        version: d.version,
    };
    let mut refs = task.task_runtime.resume_checks.clone();
    let mut matched = false;
    let mut changed = false;
    for check in &mut refs {
        let mut packet = packets::load(root, check)?;
        let p = &mut packet.proposal;
        let Some(old) = &p.decision else { continue };
        if old.id != id {
            continue;
        }
        if matched && reply.verification.is_some() {
            return Err(super::error(
                "Replacing multiple checks requires a complete diagnosis",
            ));
        }
        matched = true;
        if old.version == d.version {
            continue;
        }
        if Some(old.version)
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
        if !matches!(
            p.category,
            Category::TechnicalCondition | Category::ExternalAction
        ) || p.criterion != intervention.expected_result
        {
            return Err(super::error(
                "The response cannot replace a different prerequisite",
            ));
        }
        p.decision = Some(reference.clone());
        if packet.binding != binding::version(root, prd, task, p)? {
            return Err(super::error(
                "Retained candidate changed since the original verification request",
            ));
        }
        if let Some(check) = &reply.verification {
            p.target.clone_from(&check.target);
            p.verifier = Some(check.verifier.clone());
            if p.category == Category::ExternalAction {
                p.classification = Some(super::Classification {
                    resolution: p
                        .classification
                        .unwrap_or_else(|| p.category.classification())
                        .resolution,
                    verification: super::VerificationMethod::Automatic,
                });
            }
            p.category = Category::TechnicalCondition;
        }
        if reply.action == dm::SupervisorResponseAction::ReclassifyBlocker
            && reply
                .classification
                .is_some_and(|c| c.verification != super::VerificationMethod::Automatic)
        {
            p.verifier = None;
            p.category = Category::ExternalAction;
        }
        p.classification = reply.classification.or(p.classification);
        *check = bind_reply(root, prd, task, packet.proposal, Some(check.id.clone()))?;
        changed = true;
    }
    if !matched {
        let (category, target, verifier) = match reply.verification {
            Some(check) => (
                Category::TechnicalCondition,
                check.target,
                Some(check.verifier),
            ),
            None if reply
                .classification
                .is_some_and(|c| c.verification != super::VerificationMethod::Automatic) =>
            {
                (Category::ExternalAction, id.to_owned(), None)
            }
            None => return Ok(None),
        };
        let proposal = Proposal {
            task_id: task.id.clone(),
            phase: phase.into(),
            category,
            classification: reply.classification,
            target,
            criterion: intervention.expected_result.clone(),
            decision: Some(reference),
            verifier,
        };
        refs.push(bind_reply(root, prd, task, proposal, None)?);
        changed = true;
    }
    if !changed {
        return Ok(None);
    }
    let packets = refs
        .iter()
        .map(|r| packets::load(root, r))
        .collect::<Result<Vec<_>>>()?;
    binding::coverage(
        task,
        &packets.iter().map(|p| &p.proposal).collect::<Vec<_>>(),
    )?;
    Ok(Some(refs))
}

fn bind_reply(
    root: &Path,
    prd: &Path,
    task: &Task,
    proposal: Proposal,
    previous_packet: Option<String>,
) -> Result<CheckRef> {
    let packet = Packet {
        binding: binding::version(root, prd, task, &proposal)?,
        previous_packet,
        script_sha256: proposal
            .verifier
            .as_ref()
            .map(|v| dm::evidence_digest(v.script.as_bytes())),
        proposal,
    };
    Ok(CheckRef {
        id: packets::save(root, &packet)?,
        phase: packet.proposal.phase,
        category: packet.proposal.category,
        classification: packet.proposal.classification,
        criterion: packet.proposal.criterion,
        last: None,
        checked_at: None,
        observation_sha256: None,
    })
}

pub fn replay_after_responses(root: &Path, config: Option<&CoordinatorConfig>) -> Result<()> {
    let _queue = crate::fs_lock::AdvisoryLock::acquire(
        &root.join(".macc/state/prd-queue.lock"),
        std::time::Duration::ZERO,
        "replay supervised observations",
    )?;
    let prd = crate::prd_queue::active_path(root, config, None)?;
    process_signal(root, &prd, config, true)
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

pub fn replay_requested(root: &Path) -> bool {
    root.join(SIGNAL).is_file()
}

pub(crate) fn consume_replay(root: &Path, prd: &Path) -> Result<()> {
    if !replay_requested(root) {
        return Ok(());
    }
    let cfg = crate::load_canonical_config(&crate::ProjectPaths::from_root(root).config_path)?;
    process_signal(root, prd, cfg.automation.coordinator.as_ref(), false)
}

fn process_signal(
    root: &Path,
    prd: &Path,
    config: Option<&CoordinatorConfig>,
    force: bool,
) -> Result<()> {
    let path = root.join(SIGNAL);
    let queued = path.with_extension(format!("processing-{}", uuid::Uuid::new_v4()));
    let claimed = match std::fs::rename(&path, &queued) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(super::error(e)),
    };
    if !claimed && !force {
        return Ok(());
    }
    let replay = super::replay_at_startup(root, prd, config, &Default::default());
    if claimed {
        if replay.is_err() {
            request_replay(&crate::ProjectPaths::from_root(root))?;
        }
        std::fs::remove_file(queued).map_err(super::error)?;
    }
    replay
}
