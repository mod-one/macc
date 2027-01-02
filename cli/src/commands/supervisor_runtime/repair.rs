//! Isolated repair, independent verification, and integration against an exact base.
pub(super) mod contract;
pub(super) mod published;
use super::report::{Intervention, Progress};
use super::tool::Agent;
use super::validation_results::{self, Comparison};
use macc_core::supervisor::incident::Incident;
#[cfg(test)]
use macc_core::supervisor::SupervisorConfig;
use macc_core::{MaccError, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Diagnosis {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_wait: Option<super::owner_wait::Wait>,
    /// Issued by MACC after binding a supervisor script to a stopped task.
    #[serde(
        default,
        deserialize_with = "super::resume_checks::deserialize_ids",
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub resume_check_ids: std::collections::BTreeMap<String, Vec<String>>,
    /// Optional absolute provider reset time, copied into the durable wait policy.
    #[serde(default)]
    pub retry_at: Option<String>,
    #[serde(default)]
    pub unavailable_tool: Option<String>,
    pub summary: String,
    pub repairable: bool,
    #[serde(default)]
    pub requires_human: bool,
    #[serde(default)]
    pub task_ids: Vec<String>,
    /// Related evidence only; never authorizes repair or requeue outside this incident.
    #[serde(default)]
    pub related_task_ids: Vec<String>,
    #[serde(default)]
    pub macc_findings: Vec<String>,
    /// Blocking defect in the installed MACC runtime; project edits cannot fix it.
    #[serde(default)]
    pub macc_repair_required: bool,
    /// Concrete external authority/device requirements that source repair cannot satisfy.
    #[serde(default)]
    pub external_prerequisites: Vec<String>,
    /// No source repair is needed: restarting the coordinator resumes the
    /// work (the engine stopped on a MACC error or transient condition).
    #[serde(default)]
    pub restart_only: bool,
}
impl Diagnosis {
    pub fn waiting_for_checks(&self) -> bool {
        !self.task_ids.is_empty()
            && !self.requires_human
            && self.external_prerequisites.is_empty()
            && self.task_ids.iter().all(|id| {
                self.resume_check_ids
                    .get(id)
                    .is_some_and(|ids| !ids.is_empty())
            })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Verification {
    candidate_verdict: CandidateVerdict,
    explanation: String,
}
#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum CandidateVerdict {
    Verified,
    Defective,
    NeedsDecision,
}
const VERIFICATION_FILE: &str = ".macc/supervisor-verification.json";
/// Result of one repair round.
pub(super) struct Verified {
    pub proof: String,
    pub authority: String,
    pub patch: Option<macc_core::coordinator::repair_handoff::Overlay>,
}
pub(super) enum Outcome {
    Verified(Verified),
    Clarify(String),
}

enum Round {
    Clarify(String),
    Accepted(Verified),
    /// What the repair agent must still address, and the error if no round is left.
    Rework(String, MaccError),
}

pub fn git(root: &Path, args: &[&str]) -> Result<String> {
    let output = macc_core::git::run_git_output_mapped(root, args, "supervisor git operation")?;
    if !output.status.success() {
        return Err(MaccError::Validation(format!(
            "Supervisor git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let text = String::from_utf8(output.stdout).map_err(|e| {
        MaccError::Validation(format!("Unsupported non-UTF-8 supervisor Git output: {e}"))
    })?;
    Ok(if args.contains(&"-z") {
        text
    } else {
        text.trim().into()
    })
}
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let text = std::fs::read_to_string(path).map_err(|e| io(path, e))?;
    serde_json::from_str(&text).map_err(|e| {
        MaccError::Validation(format!(
            "Supervisor response {} is invalid: {e}",
            path.display()
        ))
    })
}
fn diagnosis_decisions(
    root: &Path,
    incident: &Incident,
) -> Result<Vec<macc_core::coordinator::decisions::Decision>> {
    let mut pending = Vec::new();
    if macc_core::coordinator::decisions::policy(root)?.enabled {
        let (store, plan) = macc_core::coordinator::decisions::active_plan(root)?;
        let mut seen = std::collections::BTreeSet::new();
        for task in incident.tasks.iter().chain(&incident.parked_tasks) {
            for answer in store.applicable_owner_answers(&plan, &task.id)? {
                if seen.insert(answer.id.clone()) {
                    pending.push(answer);
                }
            }
            if let Some(wait) = macc_core::coordinator::decisions::pending_for_task(root, &task.id)?
            {
                if seen.insert(wait.id.clone()) {
                    pending.push(store.decision(&wait.id)?);
                }
            }
        }
    }
    Ok(pending)
}

pub async fn diagnose(
    agent: &Agent,
    root: &Path,
    worktree: &Path,
    dir: &Path,
    incident: &Incident,
    config: Option<&macc_core::config::CoordinatorConfig>,
    retained: &mut Option<Diagnosis>,
) -> Result<Diagnosis> {
    let evidence =
        serde_json::to_string_pretty(incident).map_err(|e| MaccError::Validation(e.to_string()))?;
    let prompt=format!("You are the MACC supervisor diagnosing a coordinator incident. Project: {}. Isolated analysis worktree: {}. Read the original coordinator and performer logs under {}/.macc/log, the task requirements and source. Identify root causes, distinguishing project defects, missing migrations, external conditions, and MACC defects. Prefer recorded unmet_preconditions/result_explanation over normalized error fragments. Do not edit source, reset files, invoke a coordinator, change task state, or approve human gates. Write exactly one JSON object to .macc/supervisor-diagnosis.json: {{\"summary\":\"evidence-based diagnosis\",\"repairable\":true,\"requires_human\":false,\"restart_only\":false,\"task_ids\":[\"root task ids verified by evidence\"],\"macc_findings\":[\"MACC dysfunction and concrete improvement suggestions\"],\"macc_repair_required\":false,\"external_prerequisites\":[]}}. Set restart_only=true when no source change is needed and restarting the coordinator resumes the work: the coordinator stopped on a MACC engine error or a transient condition while the root tasks were intact (for example between phases: testing, reviewing, changes_requested), and their pending phase (test, review, fix, merge) will handle any project finding such as a changes-requested review. A missing human decision, external credential or explicit operator gate requires_human=true. Source/schema fixes are repairable by this authorized supervisor even when outside the original task's writable scope; a task with out_of_scope_fix names the paths, owned by another module, where its precondition must be fixed (for example an API route whose declared audience or contract does not serve the consuming web task). For an external quota, also include retry_at as an absolute RFC3339 provider reset time and unavailable_tool as its tool ID when supported by evidence; omit them when unknown. Set macc_repair_required=true when an installed MACC defect must be fixed before the selected tasks can complete; source repair here targets only the application, never the MACC product or generated .macc runtime. List concrete unavailable devices, external approvals or credentials under external_prerequisites; do not claim source edits can supply them. Keep non-blocking MACC improvement ideas in macc_findings with macc_repair_required=false. Diagnose first; do not repair in this phase.\nIncident:\n{evidence}",root.display(),worktree.display(),root.display());
    let pending = diagnosis_decisions(root, incident)?;
    let prompt=format!("{prompt}\nNative pending prerequisites and resolved owner answers (respect their exact scope, version and status; never request an already resolved rule again): {}. A blocked_external status is not proof that a human decision is required: first distinguish a repairable source precondition from a missing device, credential, approval or authority. Source recovery can be automated only for explicit intervention.source_repair_paths, under the native policy and independent verification. Legacy or actual physical interventions must remain attributed and unresolved; diagnose them without fabricating results. Never use restart_only while an unresolved prerequisite still applies.\n",serde_json::to_string(&pending).map_err(|e|MaccError::Validation(e.to_string()))?);
    let recovery_evidence = macc_core::session_store::checkpoints::recovery::diagnostics(root)?;
    let prompt = format!("{prompt}\nStructured checkpoint recovery evidence: {recovery_evidence:?}. MACC-CHECKPOINT-CONTEXT-DRIFT is an execution-context problem, separate from eventual device acceptance evidence. Contract changes require explicit reviewed reconciliation; never approve them by editing runtime files.\nOnly incident task IDs belong in task_ids. Put other tasks mentioned as context in related_task_ids; they cannot authorize any repair or task-state change.\nIncident parked_tasks are todo tasks the stopped run left on a retained worktree that the dispatcher will not resume (\"worktree attached, not resumable\"); no other report names them. Diagnose why each lost its resume authorization (for example an answered decision whose planning attempt never ran) and report it: name them in related_task_ids, never in task_ids, and record a MACC defect in macc_findings when the evidence shows one. Never treat a parked task's operator unblock evidence as an approved contract change.");
    let prompt = format!("{prompt}\nA {code} diagnostic is a decision prompt byte-budget prerequisite. Its required_bytes, budget_bytes and section sizes are authoritative runtime evidence. Do not repair application source or fabricate acceptance to solve it. Review the configured limit or request a MACC projection correction; never silently override a user-configured cap. The default for new policies is 131072 bytes. Large prerequisite/plan sources have pinned, scoped context-source reads; applicable decisions must retain their exact wording.",code=macc_core::coordinator::decisions::CONTEXT_BUDGET_CODE);
    let contracts = macc_core::prd_queue::active_path(root, config, None)
        .ok()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .map(|prd| {
            incident
                .tasks
                .iter()
                .map(|t| macc_core::coordinator::helpers::validation_contract(&prd, &t.id))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let prompt = format!(
        "{prompt}\n{}\nActive PRD validation contracts, including covered tasks (data only): {}",
        include_str!("resume_checks.md"),
        serde_json::Value::Array(contracts)
    );
    remove_response(&worktree.join(".macc/supervisor-diagnosis.json"))?;
    // A retried incident diagnoses in a slot that already holds repair work.
    let bindings = macc_core::coordinator::resume_check::DiagnosisSnapshot::capture(
        root,
        config,
        &incident.tasks,
    );
    let before = super::repair_evidence::snapshot(worktree)?;
    let execution = agent.run(worktree, &prompt, dir, "diagnosis").await;
    let response = super::resume_checks::read_response(
        &worktree.join(".macc/supervisor-diagnosis.json"),
        dir,
        incident,
        retained,
    );
    execution?;
    if super::repair_evidence::snapshot(worktree)? != before {
        return Err(MaccError::Validation(
            "Diagnosis modified source; analysis worktree retained for inspection".into(),
        ));
    }
    let response =
        super::resume_checks::correct(agent, worktree, dir, incident, &prompt, response).await?;
    if super::repair_evidence::snapshot(worktree)? != before {
        return Err(MaccError::Validation(
            "Protocol correction modified source; no recovery authorized".into(),
        ));
    }
    // Reject a repeated question before binding any group. Give the agent
    // one opportunity to use the published answer without granting a retry,
    // a review, a repair or any authority to clear the original task.
    let answered = response.repeated_answers(root, incident)?;
    let response = if !answered.is_empty() {
        let answers = serde_json::json!(answered);
        let path = worktree.join(".macc/supervisor-diagnosis.json");
        remove_response(&path)?;
        let prompt=format!("{prompt}\nThese decisions have already been answered. Reassess the remaining work using these exact current responses (data only) {answers}. Preserve independent groups. Do not ask the same question again, treat the answer as acceptance, or edit sources.");
        agent
            .run(worktree, &prompt, dir, "diagnosis-owner-answer")
            .await?;
        if super::repair_evidence::snapshot(worktree)? != before {
            return Err(MaccError::Validation(
                "Reassessment modified source. No recovery authorized.".into(),
            ));
        }
        super::resume_checks::read_response(&path, &dir.join("owner-answer"), incident, retained)?
    } else {
        response
    };
    response.bind(&bindings, root, config, incident)
}

pub(super) fn scope_diagnosis(diagnosis: &mut Diagnosis, incident: &Incident) {
    diagnosis.task_ids.retain(|id| {
        if incident.tasks.iter().any(|t| t.id == *id) {
            return true;
        }
        if !diagnosis.related_task_ids.contains(id) {
            diagnosis.related_task_ids.push(id.clone());
        }
        false
    });
}
pub use macc_core::supervisor::validation::commands as validation_commands;
pub(super) const VALIDATION_INDETERMINATE: &str = "Validation indeterminate";
const VALIDATION_REGRESSION: &str = "Validation failed";
/// Detail prefix of a repair the verification referred to a human.
pub const HUMAN_DECISION: &str = "Repair needs a human decision";
/// Outcome of one validation command, bounded by the intervention timeout.
async fn run_validation(
    worktree: &Path,
    command: &str,
    log: &Path,
    timeout: u64,
) -> Result<std::process::ExitStatus> {
    let file = std::fs::File::create(log).map_err(|e| io(log, e))?;
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file.try_clone().map_err(|e| io(log, e))?))
        .stderr(Stdio::from(file))
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.as_std_mut().process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| io(worktree, e))?;
    let _group = super::tool::ProcessGroup(child.id());
    let result = tokio::time::timeout(Duration::from_secs(timeout.max(1)), child.wait()).await;
    let status = result
        .map_err(|_| MaccError::Coordinator {
            code: "E101",
            message: format!("Validation timed out: {command}"),
        })?
        .map_err(|e| io(worktree, e))?;
    Ok(status)
}

/// Compare failed commands with their baseline before allowing integration.
async fn validate(
    worktree: &Path,
    progress: &Progress<'_>,
    report: &mut Intervention,
) -> Result<Vec<String>> {
    let dir = progress.dir;
    let commands = report.validation.clone();
    let mut preexisting = Vec::new();
    for (i, command) in commands.iter().enumerate() {
        let position = format!("{}/{}", i + 1, commands.len());
        progress.step(report, format!("Validation {position}: {command}"))?;
        let log = dir.join(format!("validation-{i}.log"));
        let repair_status = run_validation(
            worktree,
            command,
            &log,
            progress.config.validation_timeout_seconds,
        )
        .await?;
        if repair_status.success() {
            continue;
        }
        progress.step(
            report,
            format!("Validation {position} failed; re-running on the unmodified base: {command}"),
        )?;
        super::workspace::enter_baseline(&progress.paths.root, worktree, &report.incident.id)?;
        let base_log = dir.join(format!("baseline-{i}.log"));
        let baseline = run_validation(
            worktree,
            command,
            &base_log,
            progress.config.validation_timeout_seconds,
        )
        .await;
        super::workspace::restore_repair(&progress.paths.root, worktree, &report.incident.id)?;
        let base_status = baseline?;
        if base_status.success() {
            return Err(MaccError::Validation(format!(
                "{VALIDATION_REGRESSION}: {command} passes on the unmodified base and fails with the repair; see {}",
                log.display()
            )));
        }
        let comparison =
            if repair_status.code().is_some() && repair_status.code() == base_status.code() {
                validation_results::compare(&base_log, &log)?
            } else {
                Comparison::Indeterminate
            };
        match comparison {
            Comparison::Preexisting => preexisting.push(command.clone()),
            Comparison::Regression(ids) => return Err(MaccError::Validation(format!(
                "{VALIDATION_REGRESSION}: {command} introduced failing tests: {}. Compare {} and {}",
                ids.join(", "), base_log.display(), log.display()))),
            Comparison::Indeterminate => return Err(MaccError::Validation(format!(
                "{VALIDATION_INDETERMINATE}: {command}. Cannot establish comparable test results (base {base_status}, repair {repair_status}). Inspect {} and {}; retain the repair for verification. Configure a complete flat TAP 13 report with named tests or resolve the baseline failure before retrying.",
                base_log.display(), log.display()))),
        }
    }
    Ok(preexisting)
}
/// Repair, validate and independently verify, feeding a rejection back to the
/// repair agent for another round in the same worktree until the repair is
/// accepted, a human decision is needed, or `max_repair_rounds` is spent.
pub async fn fix(
    agent: &Agent,
    progress: &Progress<'_>,
    worktree: &Path,
    diagnosis: &Diagnosis,
    report: &mut Intervention,
    revalidate: bool,
    mut correction: Option<super::worker_patch::Preview>,
) -> Result<Outcome> {
    let rounds = progress.config.max_repair_rounds.max(1);
    // A kept slot may hold a repair that an earlier attempt's verification rejected.
    let mut feedback = read_json::<Verification>(&worktree.join(VERIFICATION_FILE))
        .ok()
        .filter(|previous| previous.candidate_verdict == CandidateVerdict::Defective)
        .map(|previous| previous.explanation);
    let prior = previous_repair(
        progress.dir,
        &report.incident.id,
        &diagnosis.task_ids,
        report.attempt,
    );
    let mut revalidate = revalidate;
    if diagnosis.owner_wait.is_some() || correction.is_some() {
        feedback = None;
    } else if let Some((log, previous)) = prior {
        let marker = log.join("pending-validation.json");
        if let Ok(input) = read_json::<serde_json::Value>(&marker) {
            // Only reuse source, never the last verdict. A technical interruption
            // resumes validation on the identical slot instead of editing it again.
            revalidate |= input == super::repair_evidence::snapshot(worktree)?;
        } else if let Ok(finding) = read_json::<serde_json::Value>(&log.join("last-defect.json")) {
            feedback = finding["reason"].as_str().map(str::to_owned);
        } else if let Some(reason) = previous["detail"]
            .as_str()
            .filter(|s| s.contains("Repair verification rejected after "))
            .and_then(|s| s.split_once("round(s): "))
        {
            feedback = Some(reason.1.to_owned());
        }
    }
    // Round zero rechecks an existing correction without invoking source repair.
    let mut round = if revalidate { 0 } else { 1 };
    loop {
        if round > 1 || (round == 1 && revalidate) {
            archive_round(progress.dir, round - 1)?;
        }
        let position = (round, rounds);
        let outcome = repair_round(
            agent,
            progress,
            worktree,
            diagnosis,
            report,
            position,
            feedback.as_deref(),
            &mut correction,
        )
        .await?;
        match outcome {
            Round::Clarify(reason) => {
                remove_response(&progress.dir.join("pending-validation.json"))?;
                return Ok(Outcome::Clarify(reason));
            }
            Round::Accepted(proof) => {
                remove_response(&progress.dir.join("pending-validation.json"))?;
                return Ok(Outcome::Verified(proof));
            }
            Round::Rework(reason, error) => {
                super::report::write_json(
                    &progress.dir.join("last-defect.json"),
                    &serde_json::json!({"round":round,"reason":reason}),
                )?;
                remove_response(&progress.dir.join("pending-validation.json"))?;
                if round >= rounds {
                    return Err(error);
                }
                feedback = Some(reason);
            }
        }
        round += 1;
    }
}
// Temporary worker previews are discarded after verification. Retain the last
// finding across technical attempts, scoped to this incident and repair owner.
// This is feedback only, never evidence of acceptance.
fn previous_repair(
    dir: &Path,
    incident: &str,
    ids: &[String],
    attempt: u32,
) -> Option<(std::path::PathBuf, serde_json::Value)> {
    let parent = dir.parent()?;
    for n in (1..attempt).rev() {
        let log = parent.join(format!("{}-attempt-{n}", super::report::slug(incident)));
        let Ok(mut value) = read_json::<serde_json::Value>(&log.join("report.json")) else {
            continue;
        };
        let previous = value["intervention"].take();
        if previous["incident"]["id"] != incident {
            continue;
        }
        if previous["repair_rounds"].as_u64().unwrap_or_default() == 0
            && !log.join("pending-validation.json").exists()
            && !log.join("last-defect.json").exists()
        {
            continue;
        }
        return (previous["diagnosis"]["task_ids"] == serde_json::json!(ids))
            .then_some((log, previous));
    }
    None
}
/// Keep the validation logs of a rejected round apart from the next round's.
fn archive_round(dir: &Path, round: u32) -> Result<()> {
    let archive = dir.join(format!("round-{round}"));
    std::fs::create_dir_all(&archive).map_err(|e| io(&archive, e))?;
    for entry in std::fs::read_dir(dir).map_err(|e| io(dir, e))? {
        let entry = entry.map_err(|e| io(dir, e))?;
        let name = entry.file_name();
        let text = name.to_string_lossy();
        if (text.starts_with("validation-") || text.starts_with("baseline-"))
            && text.ends_with(".log")
        {
            std::fs::rename(entry.path(), archive.join(&name)).map_err(|e| io(&archive, e))?;
        }
    }
    Ok(())
}
#[allow(clippy::too_many_arguments)]
async fn repair_round(
    agent: &Agent,
    progress: &Progress<'_>,
    worktree: &Path,
    diagnosis: &Diagnosis,
    report: &mut Intervention,
    (round, rounds): (u32, u32),
    feedback: Option<&str>,
    correction: &mut Option<super::worker_patch::Preview>,
) -> Result<Round> {
    let input_path = correction.as_ref().map(|p| p.path().to_owned());
    let worktree = input_path.as_deref().unwrap_or(worktree);
    let (root, dir) = (progress.paths.root.as_path(), progress.dir);
    let commands = report.validation.clone();
    let authority = contract::authority(root, report, diagnosis)?;
    let phase = |name: &str| {
        if round == 1 {
            name.to_string()
        } else {
            format!("{name}-round-{round}")
        }
    };
    let requirements = if diagnosis.owner_wait.is_some() {
        // This question fences publication. It is not a source repair requirement.
        Vec::new()
    } else {
        super::external_verification::exact_requirements(root, &diagnosis.task_ids)?
    };
    let retained = super::repair_evidence::retained(root, &report.incident)?;
    if round == 0 {
        progress.enter(
            report,
            "validating",
            "Revalidating retained correction without another source repair",
        )?;
    } else {
        let activity = match feedback {
            Some(_) => format!(
                "AI repair with {}, round {round}/{rounds}: addressing the rejection",
                agent.id
            ),
            None => format!("AI repair with {} in the isolated worktree", agent.id),
        };
        progress.enter(report, "repairing", activity)?;
        let rework = feedback.map(|reason| format!("\nThe previous state of this repair was rejected. Keep the valid work already in the worktree and address every point of the rejection: {reason}\nWhere test edits are authorized, an existing assertion may change only when it pins exactly the defective behaviour named in the diagnosis; justify each such change in .macc/repair-notes.md. If a point needs a decision outside your authority, do not guess: state it in .macc/repair-notes.md and leave that point unchanged.")).unwrap_or_default();
        let prompt = if correction.is_some() {
            format!("You are the authorized MACC supervisor repair agent in an isolated worktree containing the retained worker's implementation and pending edits. HEAD is the worker snapshot. Correct only the diagnosed issue within the assigned change_scope. Preserve existing work and tests. Add regression tests only where authorized by the PRD. Do not commit, modify PRDs, edit other worktrees, approve delivery or restart the coordinator. If the contract lacks a necessary product rule, write only the precise question and evidence to .macc/supervisor-question.txt. Never invent historical data or assume a missing value cannot occur. Inspect the reference history and original logs at {}. Validation commands {:?}. Task and scope: {:?}. Diagnosis: {}. {rework}", root.join(".macc/log").display(),commands,report.incident.tasks.iter().find(|t|diagnosis.task_ids.contains(&t.id)).map(|t|(&t.id,t.extra.get("change_scope"))),diagnosis.summary)
        } else {
            let prompt=format!("You are the authorized MACC supervisor repair agent in an isolated worktree. Continue the existing repair in this same worktree. Inspect and preserve previous staged, unstaged and untracked work; do not reset or clean it. Repair these diagnosed root causes: {}. Honor the assigned PRD scope and explicit exclusions. Separate prerequisite repairs require their own authorization. Preserve existing behavior and regression assertions; never bypass MFA or security, weaken tests, fabricate approval, change PRD/state/.macc metadata, or restart the coordinator. Integration rejects any change to prd.json, *.prd.json, .macc/, .env or .env.* (including .env.example): document new settings elsewhere. Use existing checks. Add regression tests only where the PRD permits. Install project dependencies if needed. Do not commit: the supervisor owns commits. Record intervention evidence and MACC improvement recommendations in .macc/repair-notes.md. Repair only prerequisites. Do not copy, import or commit unfinished implementations or evidence from performer worktrees; those remain task deliveries and must resume in their original workers. Read original logs at {}. Validation commands are {:?}; validation must demonstrate that the repair introduces no additional failing tests. Report missing external authority without guessing it.{rework}",diagnosis.summary,root.join(".macc/log").display(),commands);
            format!("{prompt}\nOnly edit the isolated repair worktree {}. Retained performer worktrees are read-only in this intervention. For a retained dev worker with E902 error_with_changes, author the minimal authorized correction in this slot even if the worker edited another part of the same file. MACC will merge compatible changes for validation and pass them back to the owner. Never copy the worker delivery. Respect explicit PRD alternatives. Do not use any installed APK for physical acceptance here. Only the worker can bind its candidate build and replay.\nAuthorized incident targets: {:?}. Related tasks {:?} are read-only context; do not implement their work or repair their independent causes.", worktree.display(), diagnosis.task_ids, diagnosis.related_task_ids)
        };
        let prompt=format!("{prompt}\nScoped PRD and decisions: {authority}\nExact native prerequisite contracts to satisfy through source repair: {}. Leave actual physical actions, credentials and human approvals unresolved.",serde_json::to_string(&requirements).map_err(|e|MaccError::Validation(e.to_string()))?);
        let scoped = diagnosis
            .owner_wait
            .as_ref()
            .and_then(|wait| wait.independent_repair.as_ref())
            .map(|scope| macc_core::git::worktree_content_tree(worktree).map(|tree| (scope, tree)))
            .transpose()?;
        let repair_result = agent.run(worktree, &prompt, dir, &phase("repair")).await;
        super::repair_evidence::unchanged(
            root,
            &report.incident,
            &retained,
            dir,
            &phase("repair"),
        )?;
        repair_result?;
        if correction.is_some() {
            let question = worktree.join(".macc/supervisor-question.txt");
            if question.is_file() && !question.is_symlink() {
                let reason = std::fs::read_to_string(&question).map_err(|e| io(&question, e))?;
                if !reason.trim().is_empty() {
                    return Ok(Round::Clarify(reason.trim().to_owned()));
                }
            }
        }
        if let Some((scope, before)) = scoped {
            scope.check(worktree, &before)?;
        }
        report.repair_rounds = round;
    }
    super::repair_changes::stage(worktree)?;
    super::report::write_json(
        &dir.join("pending-validation.json"),
        &super::repair_evidence::snapshot(worktree)?,
    )?;
    let mut resolver = super::workspace::advance::Resolver::new(agent, progress, round);
    if let Some(r) = &mut resolver {
        r.contract = authority.clone();
    }
    // Freeze only the repair that this transaction can actually validate and
    // publish. Never accept prose describing an edit in a different worker.
    let mut generated;
    let selected = if let Some(input) = correction.as_mut() {
        let task = report
            .incident
            .tasks
            .iter()
            .find(|t| diagnosis.task_ids.as_slice() == [t.id.as_str()])
            .ok_or_else(|| {
                MaccError::Validation("Correction requires one retained worker".into())
            })?;
        input.capture(root, task, report)?;
        correction
    } else {
        generated = super::worker_patch::Preview::prepare(
            root,
            worktree,
            report,
            diagnosis,
            agent,
            resolver.as_ref().map(|r| r as _),
        )
        .await?;
        &mut generated
    };
    let preview = selected.as_ref();
    let integrated = preview.map(|p| p.path().to_owned());
    let worktree = integrated.as_deref().unwrap_or(worktree);
    if preview.is_some()
        && (!requirements.is_empty()
            || (!progress.config.ai_verification_enabled && commands.is_empty()))
    {
        return Err(MaccError::Validation(
            "Worker patch requires validation and cannot resolve governed prerequisites".into(),
        ));
    }
    if let Some(integrated_preview) = preview {
        let targets = contract::targets(report, diagnosis);
        let [task] = targets.as_slice() else {
            return Err(MaccError::Validation(
                "Integrated candidate requires one owner".into(),
            ));
        };
        if let Err(error) = contract::validate_integrated(worktree, task) {
            return Ok(Round::Rework(error.to_string(), error));
        }
        super::report::write_json(
            &dir.join(format!("{}-integrity.json", phase("validation"))),
            &serde_json::json!({"tree":integrated_preview.patch.tree(),"scope":"passed","git_diff_check":"passed","project_commands":commands}),
        )?;
    } else {
        contract::validate_source(worktree, report, diagnosis)?;
    }
    if let Err(error) = super::repair_evidence::require_changes(worktree) {
        super::report::write_json(
            &dir.join("repair-source-refused.json"),
            &serde_json::json!({"worktree":worktree,"error":error.to_string(),"retained_work":retained,"commit":null,"acceptance_inferred":false}),
        )?;
        return Ok(Round::Rework(error.to_string(), error));
    }
    progress.enter(
        report,
        "validating",
        if progress.config.tests_enabled {
            "Running project validation"
        } else if integrated.is_some() {
            "Integrated scope and Git checks passed. No project test commands enabled"
        } else {
            "Project tests skipped by configuration"
        },
    )?;
    let preexisting = if let Some(p) = &preview {
        for (i, command) in commands.iter().enumerate() {
            progress.step(report, format!("Integrated worker validation: {command}"))?;
            if !run_validation(
                worktree,
                command,
                &dir.join(format!("validation-{i}.log")),
                progress.config.validation_timeout_seconds,
            )
            .await?
            .success()
            {
                let reason = format!("Integrated worker validation failed: {command}");
                return Ok(Round::Rework(reason.clone(), MaccError::Validation(reason)));
            }
            p.check()?;
        }
        p.check()?;
        Vec::new()
    } else {
        match validate(worktree, progress, report).await {
            Ok(preexisting) => preexisting,
            // A regression the repair introduced is the repair agent's to fix.
            Err(MaccError::Validation(reason)) if reason.starts_with(VALIDATION_REGRESSION) => {
                return Ok(Round::Rework(reason.clone(), MaccError::Validation(reason)));
            }
            Err(error) => return Err(error),
        }
    };
    report.preexisting_failures = preexisting.clone();
    if preview.is_none() {
        super::repair_changes::prepare(worktree, &report.incident)?;
        contract::validate_source(worktree, report, diagnosis)?;
    }
    let mut accept = |proof| {
        Round::Accepted(Verified {
            authority: authority.clone(),
            proof,
            patch: selected.take().map(|p| p.patch),
        })
    };
    let validated = super::repair_evidence::snapshot(worktree)?;
    super::report::write_json(
        &dir.join(format!("{}-source.json", phase("validation"))),
        &serde_json::json!({"source":validated,"tests_enabled":progress.config.tests_enabled,"commands":commands,"independent_verification_pending":progress.config.ai_verification_enabled,"feature_accepted":false}),
    )?;
    if !progress.config.ai_verification_enabled {
        report.repair_evidence = Some(validated);
        return Ok(accept(format!(
            "AI verification disabled by supervisor configuration; tests_enabled={}; preexisting failures={preexisting:?}", progress.config.tests_enabled
        )));
    }
    let baseline_note = if !progress.config.tests_enabled {
        " Project validation is disabled by supervisor settings (including an empty validation command list); no validation logs are expected. Review the source and regression tests without claiming commands ran.".to_string()
    } else if preexisting.is_empty() {
        String::new()
    } else {
        format!(" These validation commands fail on the unmodified base too and were not used as a gate: {preexisting:?}. For each, compare validation-N.log (with the repair) against baseline-N.log (unmodified base) in that directory, N being the position in {commands:?} counted from 0; report a defect for a new failure and identify it. Report inconclusive evidence separately.")
    };
    let rework_note = feedback.map(|reason| format!(" This is repair round {round}: an earlier state of the repair was rejected for: {reason} Check that each point is resolved and judge the whole repair again; logs of earlier rounds are under round-N/ in that directory.")).unwrap_or_default();
    let prompt = format!("Independently verify the supervisor repair candidate BEFORE publication. From the first round, inspect every applicable acceptance criterion, regression risk, error path, and interaction across changed files. Collect ALL independently actionable defects in one verdict with locations and reproducible evidence. Do not stop at the first finding. Inspect the staged tree {} in {} against the diagnosis: {}. Inspect changed documents, tests, validation evidence at {} and applicable safeguards. Never edit source. Assess the exact staged versions, including any source prerequisite contracts below. Report a candidate defect only for an observable shortcoming of these versions. The target and retained workers are expected to contain the old versions. Publication authority, merging, worker reconciliation and delivery/acknowledgement of a fresh decision context are subsequent MACC steps. Their absence cannot reject the candidate. A physical action or human vote must never be inferred. Write .macc/supervisor-verification.json as {{\"candidate_verdict\":\"verified|defective|needs_decision\",\"explanation\":\"concrete evidence\"}}. Use defective only for a specific defect requiring a source change. Use needs_decision for unresolved product intent that prevents assessment. For a sound candidate requiring publication approval return verified. {baseline_note}{rework_note} Task ids: {:?}. Source contracts: {requirements:?}", validated["index_tree"], worktree.display(), diagnosis.summary, dir.display(), diagnosis.task_ids);
    let prompt=format!("{prompt}\nScoped PRD and decisions: {authority}. Respect explicit file exclusions. Do not require new tests for documentation-only tasks.");
    let prompt = if diagnosis.owner_wait.is_some() {
        format!("{prompt} This is an isolated partial repair. Verify only the listed independent scope and regressions. The deferred owner rule must remain unchanged. Reject changes that presume its answer. Unrelated delivery and acceptance are outside this verdict.")
    } else if integrated.is_none() {
        prompt
    } else {
        format!("{prompt} This private checkout includes unfinished worker content. HEAD is its original snapshot. Review the staged supervisor delta against that snapshot. The result will go back to that worker for native acceptance and will never be published directly. Do not claim physical validation of this candidate.")
    };
    remove_response(&worktree.join(VERIFICATION_FILE))?;
    progress.enter(
        report,
        "verifying",
        format!("Independent AI verification with {}", agent.id),
    )?;
    let verification_result = agent
        .run(worktree, &prompt, dir, &phase("verification"))
        .await;
    let verification_result = match verification_result {
        Ok(_) => {
            verification_response(agent, worktree, dir, &phase("verification"), &validated).await
        }
        Err(e) => Err(e),
    };
    super::repair_evidence::unchanged(
        root,
        &report.incident,
        &retained,
        dir,
        &phase("verification"),
    )?;
    let observed = super::repair_evidence::snapshot(worktree)?;
    let source_check = if observed != validated {
        Err(MaccError::Validation(
            "Independent verifier modified validated source, index, HEAD or worktree. Inspect the verification evidence before retrying.".into(),
        ))
    } else {
        super::repair_evidence::require_changes(worktree)
    };
    super::report::write_json(
        &dir.join(format!("{}-source.json", phase("verification"))),
        &serde_json::json!({"expected":validated,"observed":observed,"unchanged":source_check.is_ok(),"error":source_check.as_ref().err().map(ToString::to_string)}),
    )?;
    source_check?;
    let verified = verification_result?;
    // A human gate always wins, including contradictory AI output.
    if verified.explanation.trim().is_empty() {
        return Err(MaccError::Validation(
            "Missing candidate verification evidence".into(),
        ));
    }
    if verified.candidate_verdict == CandidateVerdict::NeedsDecision {
        return Ok(Round::Clarify(verified.explanation));
    }
    if verified.candidate_verdict == CandidateVerdict::Verified {
        super::report::write_json(
            &dir.join("verified-repair.json"),
            &serde_json::json!({"source":validated,"independent_verification":true,"feature_accepted":false,"proof":verified.explanation}),
        )?;
        report.repair_evidence = Some(validated);
        return Ok(accept(verified.explanation));
    }
    let error = MaccError::Validation(format!(
        "Repair verification rejected after {round} repair round(s): {}",
        verified.explanation
    ));
    Ok(Round::Rework(verified.explanation, error))
}
/// A malformed envelope may be reformatted once without restarting source repair.
/// Preserve any explicit verdict and the exact verified tree.
async fn verification_response(
    agent: &Agent,
    worktree: &Path,
    dir: &Path,
    phase: &str,
    validated: &serde_json::Value,
) -> Result<Verification> {
    let path = worktree.join(VERIFICATION_FILE);
    let first = match read_json::<Verification>(&path) {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    let raw = std::fs::read_to_string(&path).map_err(|e| io(&path, e))?;
    let archive = dir.join(format!("{phase}-response.raw"));
    std::fs::write(&archive, &raw).map_err(|e| io(&archive, e))?;
    super::repair_evidence::verified(worktree, validated)?;
    // Only recover a format error when the full verdict and evidence are
    // unambiguous. Never discard unknown authority fields such as requires_human.
    let text = raw.trim();
    let body = text
        .strip_prefix("```json")
        .and_then(|v| v.strip_suffix("```"))
        .unwrap_or(text)
        .trim();
    let normalized = body
        .strip_suffix('}')
        .and_then(|v| v.trim_end().strip_suffix(','))
        .map(|v| format!("{v}}}"));
    let original = serde_json::from_str::<Verification>(normalized.as_deref().unwrap_or(body))
        .map_err(|_| first)?;
    remove_response(&path)?;
    let prompt=format!("PROTOCOL CORRECTION ONLY. Reformat your independent verification from {archive:?} into .macc/supervisor-verification.json. Preserve your existing verdict and evidence. Return exactly {{\"candidate_verdict\":\"verified|defective|needs_decision\",\"explanation\":\"original evidence\"}}. If no verdict existed, stop. Do not repeat review or modify source.");
    agent
        .run(worktree, &prompt, dir, &format!("{phase}-protocol"))
        .await?;
    super::repair_evidence::verified(worktree, validated)?;
    let fixed: Verification = read_json(&path)?;
    if fixed.candidate_verdict != original.candidate_verdict
        || fixed.explanation != original.explanation
    {
        return Err(MaccError::Validation(
            "Protocol correction changed the verification verdict".into(),
        ));
    }
    Ok(fixed)
}

fn io(path: &Path, source: std::io::Error) -> MaccError {
    MaccError::Io {
        path: path.display().to_string(),
        action: "supervisor repair".into(),
        source,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn related_diagnostic_context_cannot_authorize_outside_tasks() {
        let mut diagnosis: Diagnosis = serde_json::from_value(serde_json::json!({
            "summary":"Native devices unavailable; deployment waits for quota",
            "repairable":false,"requires_human":true,
            "external_prerequisites":["Android device"],
            "task_ids":["NATIVE","DEPLOYMENT"]
        }))
        .unwrap();
        let incident = Incident {
            id: "incident".into(),
            run_id: "run".into(),
            epoch: 1,
            reason: "blocked".into(),
            tasks: vec![macc_core::coordinator::model::Task {
                id: "NATIVE".into(),
                ..Default::default()
            }],
            recent_events: vec![],
            run_status: Some("blocked".into()),
            parked_tasks: vec![],
        };
        scope_diagnosis(&mut diagnosis, &incident);
        scope_diagnosis(&mut diagnosis, &incident);
        assert_eq!(diagnosis.task_ids, ["NATIVE"]);
        assert_eq!(diagnosis.related_task_ids, ["DEPLOYMENT"]);
        assert_eq!(diagnosis.external_prerequisites, ["Android device"]);
        assert!(diagnosis.requires_human);
        assert!(!diagnosis.repairable);
    }
    #[test]
    fn validation_requires_tests() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("package.json"),
            r#"{"scripts":{"lint":"lint"}}"#,
        )
        .unwrap();
        let config = SupervisorConfig {
            tests_enabled: true,
            ..Default::default()
        };
        assert!(validation_commands(d.path(), &config).is_err());
    }
    #[test]
    fn empty_commands_disable_tests_even_for_rust_projects() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("Cargo.toml"), "").unwrap();
        assert_eq!(
            validation_commands(d.path(), &SupervisorConfig::default()).unwrap(),
            Vec::<String>::new()
        );
    }
}

pub(super) fn remove_response(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io(path, e)),
    }
}
