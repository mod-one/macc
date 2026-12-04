//! Project directives retain the signed original; each plan gets its own native response job.
use super::{store::*, *};
use rusqlite::{OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[cfg(test)]
mod audit_regressions;
mod authority;
mod completion;
mod governance;
mod lineage;
#[cfg(test)]
mod lineage_tests;
mod queue;
mod source_recovery;
#[cfg(test)]
mod tests;

const PREFIX: &str = "project-instruction:";
const PLAN_PREFIX: &str = "project-instruction-plan:";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstructionScope {
    #[default]
    Task,
    Project,
}
impl InstructionScope {
    pub fn is_task(&self) -> bool {
        *self == Self::Task
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Project => "project",
        }
    }
}
impl std::str::FromStr for InstructionScope {
    type Err = crate::MaccError;
    fn from_str(value: &str) -> crate::Result<Self> {
        match value {
            "task" => Ok(Self::Task),
            "project" => Ok(Self::Project),
            _ => Err(error(
                "Instruction scope must be task or project (current project only)",
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectInstruction {
    pub id: String,
    pub version: u64,
    pub project_id: String,
    pub reference_branch: String,
    pub original: Decision,
    pub policy_digest: String,
    pub recorded_at: String,
    /// Derived on read: immutable authority is never rewritten by status updates.
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectInstructionPlan {
    pub directive_id: String,
    pub directive_version: u64,
    pub plan_id: Option<String>,
    pub source: String,
    pub response_id: Option<String>,
    pub graph_digest: String,
    pub status: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_error: Option<String>,
}

pub(super) fn record(
    tx: &Transaction<'_>,
    plan: &Plan,
    d: &Decision,
    p: &Policy,
) -> crate::Result<()> {
    let directive = ProjectInstruction {
        id: digest(&(plan.project_id.as_str(), d.id.as_str())),
        version: d.version,
        project_id: plan.project_id.clone(),
        reference_branch: plan.reference_branch.clone(),
        original: d.clone(),
        policy_digest: digest(p),
        recorded_at: now(),
        status: "active".into(),
    };
    let inserted = sql(tx.execute(
        "INSERT OR IGNORE INTO metadata(key,value) VALUES(?1,?2)",
        rusqlite::params![
            format!("{PREFIX}{}:{}", directive.id, directive.version),
            encode(&directive)?
        ],
    ))?;
    if inserted != 0 {
        event(tx, &plan.id, "project.instruction.recorded", &directive)?;
    }
    Ok(())
}

impl Store {
    fn instruction_records(&self) -> crate::Result<Vec<ProjectInstruction>> {
        let mut stmt = sql(self.db.prepare(
            "SELECT value FROM metadata WHERE key LIKE 'project-instruction:%' ORDER BY rowid",
        ))?;
        let rows = sql(stmt.query_map([], |r| r.get::<_, String>(0)))?;
        rows.map(|r| decode(&sql(r)?)).collect()
    }

    pub fn project_instructions(&self) -> crate::Result<Vec<ProjectInstruction>> {
        self.instruction_records()?
            .into_iter()
            .map(|mut d| {
                d.status = match self.validate_project_instruction(&d) {
                    Ok(()) => "active".into(),
                    Err(_) if self.decision(&d.original.id)?.status == "revoked" => {
                        "revoked".into()
                    }
                    Err(_) => "superseded".into(),
                };
                Ok(d)
            })
            .collect()
    }

    pub fn project_instruction_plans(&self) -> crate::Result<Vec<ProjectInstructionPlan>> {
        let jobs = self.supervisor_responses()?;
        let directives = self.project_instructions()?;
        let mut stmt = sql(self.db.prepare(
            "SELECT value FROM metadata WHERE key LIKE 'project-instruction-plan:%' ORDER BY rowid",
        ))?;
        let rows = sql(stmt.query_map([], |r| r.get::<_, String>(0)))?;
        rows.map(|r| {
            let mut item: ProjectInstructionPlan = decode(&sql(r)?)?;
            if let Some(job) = jobs.iter().find(|job| Some(&job.id) == item.response_id.as_ref()) {
                item.status = match job.status.as_str() {
                    "no_change" if item.status == "error" || job.proposal.as_ref().is_some_and(|p| p.action == SupervisorResponseAction::KeepBlocked) => "error",
                    "no_change" => "no_change", "applied" => "applied",
                    "awaiting_approval" => "awaiting_approval",
                    "applying" => "proposal", "failed" | "superseded" => "error",
                    _ => "pending",
                }.into();
                item.detail = job.detail.clone();
            }
            if directives.iter().any(|d| d.id == item.directive_id && d.version == item.directive_version && d.status != "active") {
                item.status = "error".into();
                item.detail = "Directive revoked or superseded; committed effects remain recorded, pending effects are not authorized".into();
            }
            if let Some(reason) = &item.source_error {
                item.status = "error".into();
                item.detail = reason.clone();
            }
            Ok(item)
        }).collect()
    }

    pub(super) fn project_instruction_for_response(
        &self,
        job: &SupervisedResponse,
    ) -> crate::Result<Option<ProjectInstruction>> {
        let key = format!("project-instruction-response:{}", job.id);
        let record: Option<String> = sql(self
            .db
            .query_row("SELECT value FROM metadata WHERE key=?1", [key], |r| {
                r.get(0)
            })
            .optional())?;
        record
            .map(|key| {
                let raw: String = sql(self.db.query_row(
                    "SELECT value FROM metadata WHERE key=?1",
                    [key],
                    |r| r.get(0),
                ))?;
                decode(&raw)
            })
            .transpose()
    }

    fn save_instruction_plan(&mut self, item: &ProjectInstructionPlan) -> crate::Result<()> {
        let key = format!(
            "{PLAN_PREFIX}{}",
            digest(&(&item.directive_id, item.directive_version, &item.source))
        );
        let value = encode(item)?;
        let tx = sql(self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
        let changed = sql(tx.execute("INSERT INTO metadata(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE value<>excluded.value",rusqlite::params![key,value]))?;
        if changed != 0 {
            event(
                &tx,
                item.plan_id.as_deref().unwrap_or(""),
                "project.instruction.plan",
                item,
            )?;
        }
        sql(tx.commit())
    }
}
