//! Work within one root can proceed in the supervisor slot while the owner
//! decides a separate product rule. No partial result may be published.
use super::{
    repair::{self, Diagnosis},
    report::{Intervention, Progress},
    tool::Agent,
};
use macc_core::{
    coordinator::{decisions as dm, model::Task},
    supervisor::incident::Incident,
    MaccError, Result,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::Path};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IndependentRepair {
    pub description: String,
    pub paths: Vec<String>,
}

impl IndependentRepair {
    pub fn validate(&self) -> Result<()> {
        if self.description.trim().is_empty()
            || self.paths.is_empty()
            || self.paths.len() > 64
            || self.paths.iter().any(|path| {
                path.contains(['\\', '*', '?'])
                    || path.chars().any(char::is_control)
                    || path
                        .split('/')
                        .any(|p| matches!(p, "" | "." | ".." | ".git" | ".macc"))
            })
        {
            return Err(MaccError::Validation(
                "Independent repair requires a description and exact project-relative file paths"
                    .into(),
            ));
        }
        Ok(())
    }

    pub(super) fn check(&self, slot: &Path, before: &str) -> Result<()> {
        let after = macc_core::git::worktree_content_tree(slot)?;
        let changes = repair::git(
            slot,
            &[
                "diff",
                "--no-renames",
                "--name-only",
                "-z",
                before,
                &after,
                "--",
                ":(top,exclude,glob)[.]macc/**",
            ],
        )?;
        for path in changes.split('\0').filter(|p| !p.is_empty()) {
            if !self.paths.iter().any(|allowed| allowed == path) {
                return Err(MaccError::Validation(format!("Independent repair changed {path} outside its scope. Work retained for inspection.")));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Wait {
    pub task_id: String,
    pub decision: dm::DecisionRef,
    pub question: String,
    pub independent_repair: Option<IndependentRepair>,
}

impl Wait {
    pub fn message(&self) -> String {
        format!(
            "{} · Inbox → Decisions · {} v{} · {}",
            self.task_id, self.decision.id, self.decision.version, self.question
        )
    }

    fn pending(&self, root: &Path) -> Result<()> {
        let d = dm::Store::open(root)?.decision(&self.decision.id)?;
        if !d.is_owner_question()
            || d.request.task_id != self.task_id
            || d.version != self.decision.version
            || d.status != "pending_human"
        {
            return Err(MaccError::Validation(
                "Owner answer or version changed. Refresh diagnosis before resuming retained work."
                    .into(),
            ));
        }
        Ok(())
    }
}

pub fn refresh(d: &Diagnosis, incident: &Incident) -> bool {
    d.owner_wait.is_some()
        || (d.requires_human
            && incident.tasks.iter().any(|t| {
                t.task_runtime.last_error_code.as_deref() == Some("E902")
                    && t.task_runtime.completion_kind.as_deref() == Some("error_with_changes")
                    && t.task_runtime.resume_checks.iter().any(|check| {
                        check.category
                            == macc_core::coordinator::resume_check::Category::ExternalAction
                    })
            }))
}

// A clarification opened after the worker stopped has no task-runtime
// decision_wait marker. Restore its scope from the native decision store.
pub fn pending_roots(root: &Path, incident: &Incident) -> Result<BTreeSet<String>> {
    if incident.tasks.len() < 2 || !dm::policy(root)?.enabled {
        return Ok(BTreeSet::new());
    }
    let (store, plan) = dm::active_plan(root)?;
    Ok(store
        .decisions(&plan.id)?
        .into_iter()
        .filter(|d| {
            d.is_owner_question()
                && d.status == "pending_human"
                && incident.tasks.iter().any(|t| t.id == d.request.task_id)
        })
        .map(|d| d.request.task_id)
        .collect())
}

/// A published owner response for the stopped invocation is a native handoff.
/// The coordinator still performs the checkpoint and worktree reconciliation.
pub(super) fn resume_after_publication(
    root: &Path,
    incident: &Incident,
) -> Result<Option<Diagnosis>> {
    if !incident.tasks.iter().any(eligible) || !dm::policy(root)?.enabled {
        return Ok(None);
    }
    let (store, plan) = dm::active_plan(root)?;
    let mut ids = Vec::new();
    for task in incident.tasks.iter().filter(|t| eligible(t)) {
        if store.retained_owner_answer(&plan, task)?.is_some() {
            ids.push(task.id.clone());
        }
    }
    Ok((!ids.is_empty()).then(|| Diagnosis {
        summary:format!("Owner decision applied for {}. Resume retained work under the published contract. Acceptance remains open.", ids.join(", ")),
        restart_only:true,task_ids:ids,..Default::default()
    }))
}

fn eligible(task: &Task) -> bool {
    task.state == "blocked"
        && matches!(task.current_phase(), "dev" | "review" | "fix" | "test")
        && (macc_core::coordinator::phase_diagnostics::unfinished_delivery(task)
            || macc_core::coordinator::phase_diagnostics::retained_fix_obstacle(task))
        && task.has_worktree_attached()
        && !super::scope::waiting(task)
}

/// A repair agent or independent verifier identified an unresolved product
/// rule after diagnosis. Bind it to the original stopped attempt.
pub fn clarify(
    paths: &macc_core::ProjectPaths,
    config: Option<&macc_core::config::CoordinatorConfig>,
    report: &mut Intervention,
    diagnosis: &Diagnosis,
    bindings: &macc_core::coordinator::resume_check::DiagnosisSnapshot,
    reason: &str,
) -> Result<()> {
    let task = report
        .incident
        .tasks
        .iter()
        .find(|t| {
            diagnosis.task_ids.as_slice() == [t.id.as_str()] && super::worker_patch::correction(t)
        })
        .ok_or_else(|| {
            MaccError::Validation("No single retained correction for clarification".into())
        })?;
    if !dm::policy(&paths.root)?.enabled || reason.trim().is_empty() {
        return Err(MaccError::Validation(format!(
            "{}: {reason}",
            repair::HUMAN_DECISION
        )));
    }
    let obstacle = task
        .task_runtime
        .last_error
        .as_deref()
        .unwrap_or(&diagnosis.summary);
    let topic = dm::digest(&(task.id.as_str(), task.current_phase(), obstacle));
    let question = dm::OwnerQuestion {
        task_id: task.id.clone(),
        topic: format!("correction-{}", topic.trim_start_matches("sha256:")),
        question: format!("Which rule should the retained correction follow? {reason}"),
        context: obstacle.to_owned(),
        investigated: vec![diagnosis.summary.clone()],
        recommendation: "Clarify the expected behavior before resuming the correction. Keep acceptance checks open.".into(),
    };
    let decision = bindings.ask_owner(&paths.root, config, task, &question)?;
    if decision.status != "pending_human" {
        return Err(MaccError::Validation(format!(
            "Owner decision {} already {}. Refresh the retained context.",
            decision.id, decision.status
        )));
    }
    let wait = Wait {
        task_id: task.id.clone(),
        decision: dm::DecisionRef {
            id: decision.id,
            version: decision.version,
        },
        question: decision.request.question,
        independent_repair: None,
    };
    report.detail = wait.message();
    let mut diagnosis = diagnosis.clone();
    route(&mut diagnosis, vec![wait], &report.incident);
    report.diagnosis = Some(diagnosis);
    report.status = "waiting_condition".into();
    Ok(())
}

pub async fn handle(
    agent: &Agent,
    progress: &Progress<'_>,
    slot: &Path,
    diagnosis: &Diagnosis,
    report: &mut Intervention,
) -> Result<()> {
    let wait = diagnosis.owner_wait.as_ref().expect("native owner wait");
    let root = &progress.paths.root;
    let message = wait.message();
    wait.pending(root)?;
    let task = report
        .incident
        .tasks
        .iter_mut()
        .find(|t| t.id == wait.task_id)
        .ok_or_else(|| {
            MaccError::Validation("Owner wait no longer belongs to this incident".into())
        })?;
    // ask_owner may have retired an old acceptance-only packet. Refresh
    // eligibility from the persisted task, never from model-supplied fields.
    let registry = dm::registry(root)?;
    let live = registry
        .find_task(&task.id)
        .ok_or_else(|| MaccError::Validation("Worker disappeared during diagnosis".into()))?;
    if task.branch() != live.branch()
        || task.worktree_path() != live.worktree_path()
        || task.state != live.state
    {
        return Err(MaccError::Validation(
            "Retained worker changed during diagnosis".into(),
        ));
    }
    *task = live.clone();
    let mut result = "Worker and supervisor changes retained.".to_owned();
    if let Some(scope) = wait.independent_repair.as_ref().filter(|_| {
        diagnosis.repairable
            && progress.config.repair_enabled
            && progress.config.ai_verification_enabled
            && eligible(task)
            && !super::worker_patch::correction(task)
    }) {
        scope.validate()?;
        report.validation = repair::validation_commands(root, progress.config)?;
        let mut isolated = diagnosis.clone();
        isolated.summary = format!("ONLY address this independent defect: {}. Allowed files (including tests): {:?}. Deferred owner question (do not decide, implement, or require it for this limited verification): {}. Check all regressions of this correction. Other acceptance work stays with the worker. No publication or worker restart is authorized.", scope.description, scope.paths, wait.question);
        let verified =
            match repair::fix(agent, progress, slot, &isolated, report, false, None).await? {
                repair::Outcome::Verified(verified) => verified,
                repair::Outcome::Clarify(reason) => {
                    return Err(MaccError::Validation(format!(
                        "{}: {reason}",
                        repair::HUMAN_DECISION
                    )))
                }
            };
        super::report::write_json(
            &progress.dir.join("independent-repair.json"),
            &serde_json::json!({
                "scope":scope, "decision":wait.decision,"proof":verified.proof,
                "source":report.repair_evidence,"published":false,"feature_accepted":false
            }),
        )?;
        result = format!("Independent repair verified in the supervisor worktree and retained without publication: {}", scope.description);
    }
    report.status = "waiting_condition".into();
    report.detail = format!("{message}. {result}");
    Ok(())
}

pub fn route(diagnosis: &mut Diagnosis, questions: Vec<Wait>, incident: &Incident) {
    let mut parked = BTreeSet::new();
    for q in &questions {
        diagnosis.summary.push_str(&format!(" {}", q.message()));
        parked.insert(q.task_id.clone());
    }
    super::scope::include_dependants(incident, &mut parked);
    diagnosis.task_ids.retain(|id| !parked.contains(id));
    // Ordinary independent roots keep their normal publication path.
    if diagnosis.task_ids.is_empty() {
        let wait = questions
            .into_iter()
            .max_by_key(|q| q.independent_repair.is_some())
            .expect("owner wait");
        parked.remove(&wait.task_id);
        diagnosis.task_ids.push(wait.task_id.clone());
        diagnosis.requires_human = true;
        diagnosis.restart_only = false;
        diagnosis.repairable &= wait.independent_repair.is_some();
        diagnosis.owner_wait = Some(wait);
    } else if diagnosis.external_prerequisites.is_empty() && diagnosis.repairable {
        diagnosis.requires_human = false;
    }
    diagnosis.related_task_ids.extend(parked);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn wait() -> Wait {
        Wait {
            task_id: "A".into(),
            decision: dm::DecisionRef {
                id: "question".into(),
                version: 1,
            },
            question: "Which rule?".into(),
            independent_repair: Some(IndependentRepair {
                description: "Independent input fix".into(),
                paths: vec!["input".into()],
            }),
        }
    }

    #[test]
    fn scope_covers_untracked_and_tracked_changes_without_counting_protocol_files() {
        let temp = tempfile::tempdir().unwrap();
        let slot = temp.path();
        repair::git(slot, &["init"]).unwrap();
        std::fs::write(slot.join("existing"), "original").unwrap();
        repair::git(slot, &["add", "existing"]).unwrap();
        let scope = wait().independent_repair.unwrap();
        let before = macc_core::git::worktree_content_tree(slot).unwrap();
        std::fs::create_dir(slot.join(".macc")).unwrap();
        std::fs::write(slot.join(".macc/repair-notes.md"), "notes").unwrap();
        std::fs::write(slot.join("input"), "fix").unwrap();
        scope.check(slot, &before).unwrap();
        std::fs::write(slot.join("other"), "outside").unwrap();
        assert!(scope
            .check(slot, &before)
            .unwrap_err()
            .to_string()
            .contains("other"));
        std::fs::remove_file(slot.join("other")).unwrap();
        std::fs::write(slot.join("existing"), "modified").unwrap();
        assert!(scope
            .check(slot, &before)
            .unwrap_err()
            .to_string()
            .contains("existing"));
    }

    #[test]
    fn only_a_changed_owner_answer_wakes_the_wait() {
        let mut pending = super::super::policy::Pending {
            status: "waiting".into(),
            diagnosis: Some(Diagnosis {
                requires_human: true,
                owner_wait: Some(wait()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut context =
            json!({"decision_gates":[{"id":"question","version":1,"status":"pending_human"}]});
        assert!(!super::super::policy::ready(
            Path::new("."),
            &mut pending,
            context.clone(),
            0,
            1
        ));
        context["decision_gates"][0] = json!({"id":"question","version":2,"status":"resolved"});
        assert!(super::super::policy::ready(
            Path::new("."),
            &mut pending,
            context,
            1,
            1
        ));
        assert!(pending.diagnosis.is_none());
    }

    #[test]
    fn mixed_scope_never_restarts_a_blocked_owner_or_consumer() {
        let mut incident: Incident=serde_json::from_value(json!({"id":"i","run_id":"r","epoch":1,"reason":"blocked","tasks":[
            {"id":"A","state":"blocked"},{"id":"B","state":"blocked","dependencies":["A"]},{"id":"C","state":"blocked"}
        ],"recent_events":[]})).unwrap();
        let mut d = Diagnosis {
            task_ids: vec!["A".into(), "B".into(), "C".into()],
            repairable: true,
            requires_human: true,
            ..Default::default()
        };
        route(&mut d, vec![wait()], &incident);
        assert_eq!(d.task_ids, ["C"]);
        assert_eq!(d.related_task_ids, ["A", "B"]);
        assert!(d.owner_wait.is_none() && !d.requires_human);
        d.task_ids = vec!["A".into()];
        d.restart_only = true;
        route(&mut d, vec![wait()], &incident);
        assert!(d.owner_wait.is_some() && d.requires_human && d.repairable && !d.restart_only);
        assert!(refresh(&d, &incident));
        let parked = super::super::scope::separate(&mut incident, BTreeSet::from(["A".into()]));
        assert_eq!(parked, ["A", "B"]);
        assert_eq!(incident.tasks.len(), 1);
        assert_eq!(incident.tasks[0].id, "C");
    }
}
