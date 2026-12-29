//! Durable custom messages. Receipt is never evidence of a satisfied prerequisite.
use super::{store::*, *};
use rusqlite::{OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

mod checkpoints;
mod diagnosis;
pub(crate) use checkpoints::reviewed_checkpoint_transition;
mod instruction_wait;
mod owner_resume;
mod processing;
mod proposals;
mod recovery;
mod resume;
pub(crate) use resume::stop_responses;
pub use resume::{
    check_applied_response_launch, check_supervised_resume, refresh_supervised_resume,
    ResponseResume, ResumeBlocker, ResumeImpact, UnlinkedResume,
};
#[cfg(test)]
mod tests;

const PREFIX: &str = "supervisor-response:";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SupervisedResponse {
    pub id: String,
    pub plan_id: String,
    pub decision_id: String,
    pub answer_version: u64,
    pub status: String,
    pub recorded_at: String,
    pub delivered_at: Option<String>,
    pub acknowledged_at: Option<String>,
    pub applied_at: Option<String>,
    pub interpretation: String,
    pub detail: String,
    pub proposal_decision_id: Option<String>,
    pub original: Decision,
    pub policy_digest: String,
    pub context_digest: Option<String>,
    pub prompt_digest: Option<String>,
    pub owner: Option<String>,
    pub lease_until: i64,
    pub attempts: u32,
    pub legacy: bool,
    pub proposal: Option<SupervisorResponseProposal>,
    #[serde(default)]
    pub configuration_applied: bool,
    #[serde(default)]
    pub resume: Vec<ResponseResume>,
}

/// A supervisor's question about an operator's own instruction. The operator
/// started this exchange, so it is asked even under `never_ask`: otherwise it
/// stays `investigating`, outside the Inbox, and the instruction never lands.
pub(crate) fn answers_operator(request: &Request) -> bool {
    request
        .topic
        .as_deref()
        .is_some_and(|topic| topic.starts_with(PREFIX))
}

/// Owner of a response claim: supervisor PID, its process start identity and
/// a unique token. The start identity tells a dead owner from a reused PID.
pub fn supervisor_response_owner() -> String {
    let pid = std::process::id() as i64;
    let birth = crate::process_ownership::process_identity(pid)
        .and_then(|id| id.rsplit(':').next().map(str::to_string))
        .unwrap_or_default();
    format!("supervisor-pid-{pid}@{birth}-{}", uuid::Uuid::new_v4())
}

/// False only when the owner's process is provably gone: it exited, or its
/// PID now belongs to another process. Unknown owner formats count as alive.
pub fn supervisor_owner_alive(owner: &str) -> bool {
    let Some(rest) = owner.strip_prefix("supervisor-pid-") else {
        return true;
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let Ok(pid) = digits.parse::<i64>() else {
        return true;
    };
    let Some(identity) = crate::process_ownership::process_identity(pid) else {
        return false;
    };
    match rest[digits.len()..]
        .strip_prefix('@')
        .and_then(|r| r.split('-').next())
    {
        Some(birth) if !birth.is_empty() => identity.rsplit(':').next() == Some(birth),
        _ => true,
    }
}

/// A response the next supervisor cycle may claim: queued, or processing
/// under an expired lease or a dead owner (an agent killed by a restart).
pub fn supervisor_response_reclaimable(job: &SupervisedResponse, now: i64) -> bool {
    job.status == "queued"
        || (job.status == "processing"
            && (job.lease_until < now
                || job
                    .owner
                    .as_deref()
                    .is_some_and(|owner| !supervisor_owner_alive(owner))))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorResponseContext {
    pub job: SupervisedResponse,
    pub digest: String,
    pub payload: Value,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SupervisorResponseAction {
    Context,
    Replan,
    Clarify,
    KeepBlocked,
    ProposeResumeCheck,
    RecheckCondition,
    RequestResume,
    ReclassifyBlocker,
    RequestCorrection,
}

impl SupervisorResponseAction {
    /// These actions preserve the block until the native workflow authorizes a transition.
    pub fn retains_block(self) -> bool {
        matches!(
            self,
            Self::KeepBlocked
                | Self::ProposeResumeCheck
                | Self::RecheckCondition
                | Self::RequestResume
                | Self::ReclassifyBlocker
                | Self::RequestCorrection
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ConfigurationEffect {
    pub expected_revision: String,
    /// Canonical JSON pointers, never shell commands or arbitrary file writes.
    pub changes: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DeferredVerification {
    pub task_id: String,
    pub source_task_id: String,
    pub criteria: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SupervisorResponseProposal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classification: Option<crate::coordinator::resume_check::Classification>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<crate::coordinator::resume_check::ResponseCheck>,
    pub acknowledgement: String,
    pub interpretation: String,
    pub action: SupervisorResponseAction,
    #[serde(default)]
    pub patch: Option<Patch>,
    #[serde(default)]
    pub configuration: Option<ConfigurationEffect>,
    #[serde(default)]
    pub deferred_verifications: Vec<DeferredVerification>,
    #[serde(default)]
    pub clarification: Option<String>,
}

pub(super) fn enqueue(
    tx: &Transaction<'_>,
    d: &Decision,
    policy: &Policy,
    legacy: bool,
) -> crate::Result<()> {
    let diagnosis = d.status == "blocked_external";
    let id = if diagnosis {
        digest(&("resume-diagnosis", &d.id, d.version))
    } else {
        digest(&(d.id.as_str(), d.version))
    };
    let job = SupervisedResponse {
        id: id.clone(), plan_id: d.plan_id.clone(), decision_id: d.id.clone(),
        answer_version: d.version, status: "queued".into(), recorded_at: now(),
        delivered_at: None, acknowledged_at: None, applied_at: None,
        interpretation: String::new(),
        detail: if diagnosis { "Waiting for a scoped diagnosis of an unverified external condition" } else { "Response recorded. Waiting for the supervisor; no prerequisite is satisfied by this message." }.into(),
        proposal_decision_id: None, original: d.clone(), policy_digest: digest(policy),
        context_digest: None, prompt_digest: None, owner: None, lease_until: 0,
        attempts: 0, legacy, proposal: None, configuration_applied: false, resume: Vec::new(),
    };
    let inserted = sql(tx.execute(
        "INSERT OR IGNORE INTO metadata(key,value) VALUES(?1,?2)",
        rusqlite::params![format!("{PREFIX}{id}"), encode(&job)?],
    ))?;
    if inserted != 0 {
        event(tx, &d.plan_id, "supervisor.response", &job)?;
    }
    Ok(())
}

impl Store {
    pub fn supervisor_responses(&self) -> crate::Result<Vec<SupervisedResponse>> {
        self.response_jobs(None, false)
    }

    fn response_jobs(
        &self,
        plan: Option<&str>,
        blocked_only: bool,
    ) -> crate::Result<Vec<SupervisedResponse>> {
        let mut stmt = sql(self.db.prepare(
            "SELECT value FROM metadata AS m WHERE key LIKE 'supervisor-response:%'
             AND (?1 IS NULL OR json_extract(m.value,'$.plan_id')=?1)
             AND (NOT ?2 OR EXISTS (
                 SELECT 1 FROM json_each(m.value,'$.resume') AS r
                 WHERE json_extract(r.value,'$.blocks_launch')=1
             )) ORDER BY m.rowid",
        ))?;
        let rows = sql(stmt.query_map(rusqlite::params![plan, blocked_only], |r| {
            r.get::<_, String>(0)
        }))?;
        rows.map(|r| decode(&sql(r)?)).collect()
    }
    fn supervised_response(&self, id: &str) -> crate::Result<SupervisedResponse> {
        decode(&sql(self.db.query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [format!("{PREFIX}{id}")],
            |r| r.get::<_, String>(0),
        ))?)
    }
    fn save_supervised_response(&mut self, job: &SupervisedResponse) -> crate::Result<()> {
        let tx = sql(self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))?;
        sql(tx.execute(
            "UPDATE metadata SET value=?2 WHERE key=?1",
            rusqlite::params![format!("{PREFIX}{}", job.id), encode(job)?],
        ))?;
        event(&tx, &job.plan_id, "supervisor.response", job)?;
        sql(tx.commit())
    }
    fn owned_supervised_response(
        &self,
        id: &str,
        owner: &str,
    ) -> crate::Result<SupervisedResponse> {
        let job = self.supervised_response(id)?;
        if job.status != "processing"
            || job.owner.as_deref() != Some(owner)
            || job.lease_until < chrono::Utc::now().timestamp()
        {
            return Err(error("Supervisor response lease changed or expired"));
        }
        self.check_supervised_revision(&job)?;
        Ok(job)
    }
    fn check_supervised_revision(&self, job: &SupervisedResponse) -> crate::Result<()> {
        if self.check_project_instruction_response(job)? {
            return Ok(());
        }
        self.check_task_supervised_revision(job)?;
        self.project_instruction_ancestry(job)?;
        Ok(())
    }
    pub(in crate::coordinator::decisions) fn check_task_supervised_revision(
        &self,
        job: &SupervisedResponse,
    ) -> crate::Result<()> {
        let d = self.decision(&job.decision_id)?;
        let current_policy = policy(&self.root)?;
        if d.version != job.answer_version
            || d.resolution != job.original.resolution
            || (if job.check_diagnosis() {
                d != job.original
            } else {
                d.status != "awaiting_supervisor"
            })
            || !current_policy.enabled
            || digest(&current_policy) != job.policy_digest
        {
            return Err(error(
                "Response or policy changed; the supervisor proposal is no longer applicable",
            ));
        }
        if d.request.expires_at.as_ref().is_some_and(|s| {
            chrono::DateTime::parse_from_rfc3339(s)
                .is_ok_and(|at| at.timestamp() <= chrono::Utc::now().timestamp())
        }) {
            return Err(error(
                "The response request expired; obtain a current revision before applying effects",
            ));
        }
        self.verify_human_binding(&d, &current_policy)?;
        Ok(())
    }
    pub fn record_supervisor_delivery(
        &mut self,
        id: &str,
        owner: &str,
        prompt_digest: &str,
    ) -> crate::Result<()> {
        let _lock = self.mutation_lock()?;
        let mut job = self.owned_supervised_response(id, owner)?;
        job.delivered_at = Some(now());
        job.prompt_digest = Some(prompt_digest.into());
        self.save_supervised_response(&job)
    }
    pub fn fail_supervisor_response(
        &mut self,
        id: &str,
        owner: &str,
        detail: &str,
    ) -> crate::Result<()> {
        let _lock = self.mutation_lock()?;
        let mut job = self.supervised_response(id)?;
        if job.owner.as_deref() != Some(owner) {
            return Err(error("Supervisor response owner changed"));
        }
        job.status = "failed".into();
        job.detail = detail.into();
        job.owner = None;
        self.save_supervised_response(&job)
    }
    /// Infrastructure cooldown is not a new semantic attempt or an applied effect.
    pub fn defer_supervisor_response(
        &mut self,
        id: &str,
        owner: &str,
        detail: &str,
    ) -> crate::Result<()> {
        let _lock = self.mutation_lock()?;
        let mut job = self.owned_supervised_response(id, owner)?;
        job.status = "queued".into();
        job.detail = detail.into();
        job.owner = None;
        job.attempts = job.attempts.saturating_sub(1);
        self.save_supervised_response(&job)
    }
}

/// What an operator instruction can and cannot do, shown before it is sent.
pub const INSTRUCTION_CAPABILITIES: &str = "An instruction can change acceptance criteria, defer a check to a later verification task, or add a task; the supervisor proposes the change and MACC applies it. It cannot declare a check passed, mark a task validated, or merge work that was not delivered.";

const INSTRUCTION_QUESTION: &str =
    "Reconcile the operator instruction before resuming retained work";

/// `task` waits on a decision filed by another task: an instruction about that
/// decision belongs to its owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstructionRoute {
    pub owner_task: String,
    pub decision_id: String,
    pub question: String,
    /// Instructions need a blocked target; an unblocked owner cannot take one.
    pub owner_blocked: bool,
}

impl InstructionRoute {
    pub fn notice(&self, task: &str) -> String {
        if self.owner_blocked {
            format!(
                "{task} waits on decision {} (\"{}\"), which belongs to {}: an instruction about it should go to {}.",
                short(&self.decision_id), self.question, self.owner_task, self.owner_task
            )
        } else {
            format!(
                "{task} waits on decision {} (\"{}\"), which belongs to {}; {} is not blocked, so the instruction stays on {task}.",
                short(&self.decision_id), self.question, self.owner_task, self.owner_task
            )
        }
    }
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

pub fn instruction_route(
    root: &std::path::Path,
    task_id: &str,
) -> crate::Result<Option<InstructionRoute>> {
    let (store, plan) = active_plan(root)?;
    let registry = registry_for_plan(root, &plan)?;
    // The wait recorded on the task names its decision whatever that
    // decision's status (an answered `awaiting_effects` one included).
    let recorded = registry
        .find_task(task_id)
        .and_then(crate::coordinator::phase_diagnostics::decision_wait_id)
        .and_then(|id| store.decision(id).ok())
        .map(|d| (d.id, d.request.task_id, d.request.question));
    let wait = match recorded {
        Some(wait) => Some(wait),
        None => {
            super::pending_for_task(root, task_id)?.map(|w| (w.id, w.owner_task_id, w.question))
        }
    };
    let Some((decision_id, owner, question)) = wait else {
        return Ok(None);
    };
    if owner.is_empty() || owner == task_id {
        return Ok(None);
    }
    Ok(Some(InstructionRoute {
        owner_blocked: registry
            .find_task(&owner)
            .is_some_and(|t| t.state == "blocked"),
        owner_task: owner,
        decision_id,
        question,
    }))
}

/// A recorded instruction and the older instructions on the same subject.
#[derive(Debug, Clone)]
pub struct InstructionReceipt {
    pub decision: Decision,
    /// Older instructions (and the supervisor questions about them) withdrawn
    /// because this one replaces them.
    pub withdrawn: Vec<String>,
    /// Older instructions that could not be withdrawn automatically (secure
    /// approval requires an attested withdrawal): withdraw them in Inbox.
    pub still_open: Vec<String>,
}

impl InstructionReceipt {
    pub fn notice(&self) -> Option<String> {
        let mut parts = vec![];
        if !self.withdrawn.is_empty() {
            parts.push(format!(
                "Replaced older instruction(s) on the same subject: {} (withdrawn).",
                self.withdrawn
                    .iter()
                    .map(|id| short(id))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !self.still_open.is_empty() {
            parts.push(format!(
                "Older instruction(s) on the same subject are still open: {}. Withdraw them in Inbox so they do not compete with this one.",
                self.still_open.iter().map(|id| short(id)).collect::<Vec<_>>().join(", ")
            ));
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }
}

/// Record an instruction, then withdraw the older unresolved instructions it
/// replaces: those on the same task, or on a task waiting on a decision owned
/// by this one, together with the supervisor questions they raised.
pub fn submit_instruction(
    root: &std::path::Path,
    task_id: &str,
    instruction: &str,
    evidence: &str,
    scope: InstructionScope,
) -> crate::Result<InstructionReceipt> {
    let decision = submit_unblock_instruction_scoped(root, task_id, instruction, evidence, scope)?;
    let (mut store, plan) = active_plan(root)?;
    let actor = crate::service::coordinator_workflow::operator_identity(root);
    let mut receipt = InstructionReceipt {
        decision,
        withdrawn: vec![],
        still_open: vec![],
    };
    let unresolved = |status: &str| {
        matches!(
            status,
            "pending_human"
                | "investigating"
                | "awaiting_supervisor"
                | "blocked_external"
                | "investigating_requested"
                | "conditional"
        )
    };
    let older: Vec<Decision> = store
        .decisions(&plan.id)?
        .into_iter()
        .filter(|d| d.id != receipt.decision.id)
        .filter(|d| d.request.kind == "intervention" && d.request.question == INSTRUCTION_QUESTION)
        .filter(|d| unresolved(&d.status))
        .collect();
    let jobs = store.supervisor_responses()?;
    for old in older {
        let same_subject = old.request.task_id == task_id
            || instruction_route(root, &old.request.task_id)?
                .is_some_and(|route| route.owner_task == task_id);
        if !same_subject {
            continue;
        }
        let reason = format!(
            "Replaced by instruction {} on {task_id}",
            receipt.decision.id
        );
        // Questions the supervisor raised about the old instruction go with it.
        let topics: Vec<String> = jobs
            .iter()
            .filter(|job| job.decision_id == old.id)
            .map(|job| format!("{PREFIX}{}", job.id))
            .collect();
        let children: Vec<Decision> = store
            .decisions(&plan.id)?
            .into_iter()
            .filter(|d| d.request.topic.as_ref().is_some_and(|t| topics.contains(t)))
            .filter(|d| unresolved(&d.status))
            .collect();
        for d in children.iter().chain(std::iter::once(&old)) {
            match store.withdraw_request(&d.id, d.version, &reason, &actor, None) {
                Ok(_) => receipt.withdrawn.push(d.id.clone()),
                Err(error) => {
                    tracing::info!(decision = %d.id, %error, "Older instruction left open");
                    receipt.still_open.push(d.id.clone());
                }
            }
        }
    }
    Ok(receipt)
}

/// A task change request is durable authority input, not a registry unlock.
pub fn submit_unblock_instruction(
    root: &std::path::Path,
    task_id: &str,
    instruction: &str,
    evidence: &str,
) -> crate::Result<Decision> {
    submit_unblock_instruction_scoped(root, task_id, instruction, evidence, InstructionScope::Task)
}

pub fn submit_unblock_instruction_scoped(
    root: &std::path::Path,
    task_id: &str,
    instruction: &str,
    evidence: &str,
    scope: InstructionScope,
) -> crate::Result<Decision> {
    let p = policy(root)?;
    if !p.enabled {
        return Err(error(
            "Enable versioned decisions before submitting an instruction; the task remains blocked",
        ));
    }
    if instruction.trim().is_empty() {
        return Err(error("An exact nonempty instruction is required"));
    }
    let (mut store, plan) = active_plan(root)?;
    let registry = registry_for_plan(root, &plan)?;
    let task = registry
        .find_task(task_id)
        .ok_or_else(|| error("Task is outside the selected plan"))?;
    if task.state != "blocked" {
        return Err(error("Instruction requires a blocked task"));
    }
    let actor = crate::service::coordinator_workflow::operator_identity(root);
    // The submission's subject is the current task contract and its blocked
    // state. Repeating an instruction after either changed (for example after a
    // published replan) is a new request, not a replay of the old one.
    let contract = digest(&super::graph::contract(super::graph::task(
        &plan.graph,
        task_id,
    )?));
    let request: Request = serde_json::from_value(json!({
        "idempotency_key":format!("unblock-instruction:{}",digest(&(&plan.id,task_id,instruction,evidence,scope,&task.task_runtime.claim_id,&contract,&task.task_runtime.last_error_message))),
        "kind":"intervention", "task_id":task_id, "scope":"task", "response_draft":instruction,"response_draft_scope":scope,
        "question":"Reconcile the operator instruction before resuming retained work",
        "context":format!("Blocked task: {}\nOperator supplied evidence (not a passed check): {evidence}", task.task_runtime.last_error_message.as_deref().unwrap_or("unknown")),
        "investigated":["Read the current blocked task and exact operator instruction"],
        "recommendation":"Have the supervisor reconcile the exact instruction under current governance; keep unavailable verification explicit",
        "risk":"high", "intervention":{"action":"Explain the requested change","inaccessible_reason":"The current task contract or precondition prevents progress","expected_result":"A governed reconciliation, not an inferred successful test"}
    })).map_err(|e| error(e.to_string()))?;
    let d = store.submit(&plan, request, &actor, "human", &p)?;
    store.record_instruction_target(&plan, &d, task)?;
    if d.resolution.as_ref().is_some_and(|r| r.text == instruction) {
        return Ok(d);
    }
    // Secure deployments use the existing Inbox broker/challenge flow. Persist
    // the exact draft, but do not manufacture a human signature or queue effects.
    if p.trust_mode == "secure_approval" {
        return Ok(d);
    }
    store.answer_details(
        &d.id,
        d.version,
        &AnswerInput {
            instruction_scope: scope,
            response_mode: Some(AnswerMode::Custom),
            text: instruction.into(),
            ..Default::default()
        },
        &actor,
        &p,
    )
}
