//! One task is the atomic unit. Never admit half a prerequisite set.
use super::super::owner_wait::{IndependentRepair, Wait};
use super::*;
use macc_core::coordinator::decisions::OwnerQuestion;
use macc_core::coordinator::{decisions::SupervisorResponseAction as Action, model::Task};
use serde_json::Value;

fn invalid(message: impl std::fmt::Display) -> MaccError {
    MaccError::Validation(format!("Invalid resume check proposals: {message}"))
}

pub(super) fn split(
    values: Value,
    scope: &[String],
) -> Result<std::collections::BTreeMap<String, Vec<Value>>> {
    let mut groups = std::collections::BTreeMap::<String, Vec<Value>>::new();
    if values.is_null() {
        return Ok(groups);
    }
    let Value::Array(values) = values else {
        return Err(invalid("expected an array"));
    };
    for value in values {
        let id = value["task_id"]
            .as_str()
            .filter(|id| scope.iter().any(|t| t == id))
            .ok_or_else(|| invalid("Resume check must name a diagnosed incident root"))?;
        groups.entry(id.into()).or_default().push(value);
    }
    Ok(groups)
}

pub(super) enum Group {
    Existing,
    Proposals(Vec<Proposal>),
    Owner(OwnerQuestion, Option<IndependentRepair>),
}

#[derive(Debug)]
pub(super) enum Registered {
    Checks(Vec<(Proposal, String)>),
    Owner(Wait),
}

pub(super) fn register(
    bindings: &DiagnosisSnapshot,
    root: &Path,
    config: Option<&CoordinatorConfig>,
    task: &Task,
    group: Vec<Value>,
) -> Result<Registered> {
    match parse(task, group)? {
        Group::Existing => bindings
            .existing(root, config, task)
            .map(Registered::Checks),
        Group::Proposals(proposals) => {
            let ids = bindings.register(root, config, &proposals)?;
            Ok(Registered::Checks(proposals.into_iter().zip(ids).collect()))
        }
        Group::Owner(question, independent_repair) => {
            let d = bindings.ask_owner(root, config, task, &question)?;
            if d.status != "pending_human" {
                return Err(invalid(format!(
                    "Decision {} is already {}. Refresh the diagnosis using the recorded response.",
                    d.id, d.status
                )));
            }
            Ok(Registered::Owner(Wait {
                task_id: task.id.clone(),
                decision: macc_core::coordinator::decisions::DecisionRef {
                    id: d.id,
                    version: d.version,
                },
                question: d.request.question,
                independent_repair,
            }))
        }
    }
}

/// Parse the complete group before any registration or replay.
pub(super) fn parse(task: &Task, group: Vec<Value>) -> Result<Group> {
    if let [value] = group.as_slice() {
        if value["action"] == "request_owner_decision" {
            let mut item = value.clone();
            let fields = item
                .as_object_mut()
                .ok_or_else(|| invalid("Expected a question"))?;
            fields.remove("action");
            let scope: Option<IndependentRepair> = fields
                .remove("independent_repair")
                .map(serde_json::from_value)
                .transpose()
                .map_err(invalid)?;
            let question: OwnerQuestion = serde_json::from_value(item).map_err(invalid)?;
            question.validate().map_err(invalid)?;
            if question.task_id != task.id
                || task.state != "blocked"
                || task.is_human_approval_gate()
            {
                return Err(invalid(
                    "Expected a stopped incident root without an approval gate",
                ));
            }
            if let Some(scope) = &scope {
                scope.validate().map_err(invalid)?;
            }
            return Ok(Group::Owner(question, scope));
        }
    }
    let count = group.len();
    let mut proposals = Vec::new();
    for mut value in group {
        let action: Option<Action> = value
            .as_object_mut()
            .and_then(|o| o.remove("action"))
            .map(serde_json::from_value)
            .transpose()
            .map_err(invalid)?;
        if matches!(
            action,
            Some(Action::RequestResume | Action::RecheckCondition)
        ) {
            if count != 1 || value.as_object().is_none_or(|o| o.len() != 1) {
                return Err(invalid(
                    "Replay takes the task ID only, and uses every registered check",
                ));
            }
            return Ok(Group::Existing);
        }
        let proposal: Proposal = serde_json::from_value(value).map_err(invalid)?;
        if proposal.category == Category::ExternalAction
            && proposal.decision.is_none()
            && task.task_runtime.last_error_code.as_deref() == Some("E902")
            && task.task_runtime.completion_kind.as_deref() == Some("error_with_changes")
            && task.task_runtime.unmet_preconditions.is_empty()
            && task.blocked_on_external.is_none()
        {
            return Err(invalid("Unfinished acceptance cannot become a manual wait. For a missing owner rule use request_owner_decision with independent_repair if possible. Report genuine inaccessible resources in external_prerequisites."));
        }
        match action {
            None => (),
            Some(Action::ProposeResumeCheck)
                if proposal.category == Category::TechnicalCondition =>
            {
                ()
            }
            Some(Action::ReclassifyBlocker) if proposal.classification.is_some() => (),
            Some(Action::RequestCorrection)
                if proposal.category == Category::ReviewCorrection
                    && task.state == "changes_requested"
                    && !super::super::scope::waiting(task) =>
            {
                ()
            }
            _ => {
                return Err(invalid(
                    "Action is incompatible with the prerequisite or retained phase",
                ))
            }
        }
        if let Some(classification) = proposal.classification {
            classification
                .validate(proposal.category)
                .map_err(invalid)?;
        }
        if (proposal.category == Category::TechnicalCondition) != proposal.verifier.is_some() {
            return Err(invalid("Only a technical condition takes a verifier"));
        }
        proposals.push(proposal);
    }
    Ok(Group::Proposals(proposals))
}

#[test]
fn invalid_check_parks_its_task_and_consumers_without_blocking_independent_source_repair() {
    let incident:Incident=serde_json::from_value(serde_json::json!({
        "id":"i","run_id":"run","epoch":1,"reason":"blocked","recent_events":[],
        "tasks":[{"id":"DEVICE","state":"blocked"},{"id":"CONSUMER","state":"blocked","dependencies":["DEVICE"]},{"id":"SOURCE","state":"failed"}]
    })).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let response:Response=serde_json::from_value(serde_json::json!({
        "summary":"One missing program","task_ids":["DEVICE","CONSUMER","SOURCE"],"repairable":true,
        "resume_checks":[{"task_id":"DEVICE","action":"propose_resume_check","category":"technical_condition"}]
    })).unwrap();
    let snapshot = DiagnosisSnapshot::capture(dir.path(), None, &incident.tasks);
    let result = response
        .bind(&snapshot, dir.path(), None, &incident)
        .unwrap();
    assert_eq!(result.task_ids, ["SOURCE"]);
    assert_eq!(result.related_task_ids, ["CONSUMER", "DEVICE"]);
    assert!(result.repairable && result.summary.contains("recovery withheld"));
}

#[test]
fn supervisor_cannot_grant_a_fix_or_report_success_in_a_replay_request() {
    let dir = tempfile::tempdir().unwrap();
    let task: Task =
        serde_json::from_value(serde_json::json!({"id":"A","state":"blocked"})).unwrap();
    let snapshot = DiagnosisSnapshot::capture(dir.path(), None, std::slice::from_ref(&task));
    for payload in [
        serde_json::json!({"action":"request_resume","task_id":"A","ready":true}),
        serde_json::json!({"action":"request_correction","task_id":"A","category":"review_correction","target":"worker","phase":"fix","criterion":"fix"}),
    ] {
        let error = register(&snapshot, dir.path(), None, &task, vec![payload]).unwrap_err();
        assert!(error.to_string().contains("Invalid resume check proposals"));
    }
}
