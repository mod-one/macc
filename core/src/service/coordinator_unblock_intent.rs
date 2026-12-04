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
    },
}

impl UnblockOutcome {
    pub fn message(&self) -> String {
        match self {
            Self::Applied { task_id } => format!("Task {task_id} unblocked using the supplied evidence. No verification result was declared by this action."),
            Self::Recorded { task_id, decision_id, version, status } if status != "awaiting_supervisor" => format!(
                "Instruction draft saved for {task_id}: decision {decision_id} v{version} ({status}). Open Inbox to review and independently approve the exact response. CLI: inspect `macc decisions show {decision_id}`, then use `macc decisions answer {decision_id} --version {version} --response-mode custom --text <exact-message> --challenge` and submit its signed --attestation-file. No response was transmitted and the task remains blocked."
            ),
            Self::Recorded { task_id, decision_id, version, status } => format!(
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
        let decision = dm::submit_unblock_instruction_scoped(
            &paths.root,
            task_id,
            instruction,
            evidence,
            instruction_scope,
        )?;
        return Ok(UnblockOutcome::Recorded {
            task_id: task_id.into(),
            decision_id: decision.id,
            version: decision.version,
            status: decision.status,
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

pub(crate) fn parse_args(args: &[String]) -> Result<CoordinatorCommand> {
    let values = parse_named_args(
        args,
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
    Ok(CoordinatorCommand::UnblockTask {
        task_id: task_id.clone(),
        evidence,
        instruction,
        instruction_scope,
    })
}

#[cfg(test)]
#[path = "coordinator_unblock_intent_tests.rs"]
mod tests;
