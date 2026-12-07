//! Evidence applies a native unblock; instructions request governed reconciliation.
use super::super::*;
use crate::coordinator::decisions as dm;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum UnblockOutcome {
    Applied {
        task_id: String,
    },
    Recorded {
        task_id: String,
        decision_id: String,
        version: u64,
        status: String,
        /// Routing advice and replaced older instructions, when any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notice: Option<String>,
    },
}

impl UnblockOutcome {
    pub fn message(&self) -> String {
        let base = self.base_message();
        match self {
            Self::Recorded {
                notice: Some(notice),
                ..
            } => format!("{base}\n{notice}"),
            _ => base,
        }
    }

    fn base_message(&self) -> String {
        match self {
            Self::Applied { task_id } => format!("Task {task_id} unblocked using the supplied evidence. No verification result was declared by this action.\nRecorded as evidence only: the performer reads it as information, not as an instruction. To change acceptance criteria or the plan, use `macc coordinator unblock-task --task {task_id} --instruction \"<change request>\"`."),
            Self::Recorded { task_id, decision_id, version, status, .. } if status != "awaiting_supervisor" => format!(
                "Instruction draft saved for {task_id}: decision {decision_id} v{version} ({status}). Open Inbox to review and independently approve the exact response. CLI: inspect `macc decisions show {decision_id}`, then use `macc decisions answer {decision_id} --version {version} --response-mode custom --text <exact-message> --challenge` and submit its signed --attestation-file. No response was transmitted and the task remains blocked."
            ),
            Self::Recorded { task_id, decision_id, version, status, .. } => format!(
                "Instruction recorded for {task_id}: decision {decision_id} v{version} ({status}). The task remains blocked while the supervisor prepares authorized changes. Inspect `macc decisions show {decision_id}`; if the supervisor is stopped, start it with `macc supervisor start`."
            ),
        }
    }
}

pub fn submit_intent(
    paths: &ProjectPaths,
    coordinator_cfg: Option<&CoordinatorConfig>,
    env_cfg: &CoordinatorEnvConfig,
    task_id: &str,
    evidence: &str,
    instruction: Option<&str>,
) -> Result<UnblockOutcome> {
    submit_intent_scoped(
        paths,
        coordinator_cfg,
        env_cfg,
        task_id,
        evidence,
        instruction,
        dm::InstructionScope::Task,
    )
}

pub fn submit_intent_scoped(
    paths: &ProjectPaths,
    coordinator_cfg: Option<&CoordinatorConfig>,
    env_cfg: &CoordinatorEnvConfig,
    task_id: &str,
    evidence: &str,
    instruction: Option<&str>,
    instruction_scope: dm::InstructionScope,
) -> Result<UnblockOutcome> {
    if let Some(instruction) = instruction {
        if instruction.trim().is_empty() {
            return Err(MaccError::Validation(
                "--instruction must not be empty".into(),
            ));
        }
        if !dm::policy(&paths.root)?.enabled {
            return Err(MaccError::Validation(
                "Decision management is disabled. Review and explicitly enable it with `macc decisions config --enabled true` before submitting an instruction; the task was not unblocked.".into(),
            ));
        }
        let route = dm::instruction_route(&paths.root, task_id).ok().flatten();
        let receipt = dm::submit_instruction(
            &paths.root,
            task_id,
            instruction,
            evidence,
            instruction_scope,
        )?;
        let notice: Vec<String> = route
            .map(|r| r.notice(task_id))
            .into_iter()
            .chain(receipt.notice())
            .collect();
        return Ok(UnblockOutcome::Recorded {
            task_id: task_id.into(),
            decision_id: receipt.decision.id,
            version: receipt.decision.version,
            status: receipt.decision.status,
            notice: (!notice.is_empty()).then(|| notice.join(" ")),
        });
    }
    if instruction_scope != dm::InstructionScope::Task {
        return Err(MaccError::Validation("--instruction-scope project requires --instruction; evidence cannot authorize project changes".into()));
    }
    super::execute(paths, coordinator_cfg, env_cfg, task_id, evidence)?;
    Ok(UnblockOutcome::Applied {
        task_id: task_id.into(),
    })
}

/// Valueless flag confirming that instruction-like `--evidence` is evidence.
pub(crate) const EVIDENCE_ONLY_FLAG: &str = "--evidence-only";

/// Imperative openings that make evidence read as an order. Evidence reaches
/// the performer labelled "not an instruction", so an order sent this way is
/// silently ignored. Kept narrow on purpose: past-tense observations ("Added",
/// "Removed") and nouns ("Changes", "Update:") do not match.
const IMPERATIVE_OPENINGS: &[&str] = &[
    "please",
    "kindly",
    "mark",
    "keep",
    "leave",
    "postpone",
    "defer",
    "skip",
    "drop",
    "remove",
    "delete",
    "ignore",
    "modify",
    "replace",
    "accept",
    "validate",
    "approve",
    "waive",
    "treat",
    "consider",
    "do not",
    "don't",
    "dont",
    "make sure",
    "merci de",
    "veuillez",
    "garde",
    "gardez",
    "marque",
    "marquez",
    "laisse",
    "laissez",
    "reporte",
    "reportez",
    "ignorez",
    "supprime",
    "supprimez",
    "validez",
    "ne pas",
    "il faut",
];

/// Sentence of `evidence` that reads as an instruction, if any.
pub(crate) fn instruction_like_evidence(evidence: &str) -> Option<&str> {
    evidence
        .split(['.', '!', '?', ';', '\n'])
        .map(str::trim)
        .find(|sentence| {
            let mut lower = sentence.to_lowercase();
            for connector in ["and ", "then ", "also ", "so ", "but ", "et ", "puis "] {
                if let Some(rest) = lower.strip_prefix(connector) {
                    lower = rest.trim_start().to_string();
                }
            }
            IMPERATIVE_OPENINGS.iter().any(|opening| {
                lower
                    .strip_prefix(opening)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', ',']))
            })
        })
}

pub(crate) fn parse_args(args: &[String]) -> Result<CoordinatorCommand> {
    let evidence_only = args.iter().any(|arg| arg == EVIDENCE_ONLY_FLAG);
    let args: Vec<String> = args
        .iter()
        .filter(|arg| *arg != EVIDENCE_ONLY_FLAG)
        .cloned()
        .collect();
    let values = parse_named_args(
        &args,
        &[
            "--task",
            "--evidence",
            "--instruction",
            "--instruction-scope",
        ],
    )?;
    let task_id = values
        .get("--task")
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| MaccError::Validation("unblock-task requires --task <id>".into()))?;
    let instruction = values.get("--instruction").cloned();
    let instruction_scope = values
        .get("--instruction-scope")
        .map(|v| v.parse())
        .transpose()?
        .unwrap_or_default();
    if instruction_scope == dm::InstructionScope::Project && instruction.is_none() {
        return Err(MaccError::Validation(
            "--instruction-scope project requires --instruction".into(),
        ));
    }
    let evidence = values.get("--evidence").cloned().unwrap_or_default();
    if instruction.as_ref().is_some_and(|s| s.trim().is_empty()) {
        return Err(MaccError::Validation(
            "--instruction must not be empty".into(),
        ));
    }
    if instruction.is_none() && evidence.trim().is_empty() {
        return Err(MaccError::Validation(
            "unblock-task requires --evidence <proof> or --instruction <change request>. Instructions wait for the supervisor; they do not directly unblock a task.".into(),
        ));
    }
    // The flag only qualifies a pure evidence unblock.
    let evidence_only = evidence_only && instruction.is_none();
    if instruction.is_none() && !evidence_only {
        if let Some(sentence) = instruction_like_evidence(&evidence) {
            return Err(MaccError::Validation(format!(
                "--evidence reads as an instruction: \"{sentence}\". Evidence only unblocks the task: the performer receives it as information, not as an instruction, and no acceptance criterion or plan change is made. To change acceptance criteria or the plan, send it with --instruction \"<change request>\" (the supervisor proposes the change; the task stays blocked until it is applied), optionally keeping observations in --evidence. If this text really is only evidence, add {EVIDENCE_ONLY_FLAG}. The task was not unblocked."
            )));
        }
    }
    Ok(CoordinatorCommand::UnblockTask {
        task_id: task_id.clone(),
        evidence,
        instruction,
        instruction_scope,
        evidence_only,
    })
}

#[cfg(test)]
#[path = "coordinator_unblock_intent_tests.rs"]
mod tests;
