//! One format-only retry before binding. Never repeat a repair, review or registration.
use super::super::{repair::remove_response, tool::Agent};
use super::*;
use serde_json::Value;

fn problems_for(response: &Response, incident: &Incident) -> Result<Vec<(String, String)>> {
    let groups = group::split(response.resume_checks.clone(), &response.diagnosis.task_ids)?;
    let mut errors = vec![];
    let d = &response.diagnosis;
    if groups.is_empty()
        && d.requires_human
        && !d.macc_repair_required
        && d.external_prerequisites.is_empty()
    {
        if let [id] = d.task_ids.as_slice() {
            if incident.tasks.iter().any(|t| {
                t.id == *id
                    && (macc_core::coordinator::phase_diagnostics::unfinished_delivery(t)
                        || macc_core::coordinator::phase_diagnostics::retained_fix_obstacle(t))
            }) {
                errors.push((id.clone(), "Explain the indispensable human input. Use request_owner_decision for a missing product rule and identify independent repairs. Never infer a question from unfinished acceptance work.".to_owned()));
            }
        }
    }
    for (id, values) in groups {
        let task = incident
            .tasks
            .iter()
            .find(|t| t.id == id)
            .ok_or_else(|| MaccError::Validation("Unknown incident root".into()))?;
        if let Err(e) = group::parse(task, values) {
            errors.push((id, e.to_string()));
        }
    }
    Ok(errors)
}

fn replace_invalid(
    original: &mut Response,
    revised: Response,
    errors: &[(String, String)],
    incident: &Incident,
) -> Result<()> {
    let ids = errors.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
    let mut fixed = group::split(revised.resume_checks, &original.diagnosis.task_ids)?;
    let mut groups = group::split(original.resume_checks.clone(), &original.diagnosis.task_ids)?;
    for task in incident.tasks.iter().filter(|t| ids.contains(&t.id)) {
        if let Some(values) = fixed.remove(&task.id) {
            if group::parse(task, values.clone()).is_ok() {
                groups.insert(task.id.clone(), values);
            }
        }
        // An omitted group cannot release a previously rejected task.
    }
    original.resume_checks = Value::Array(groups.into_values().flatten().collect());
    Ok(())
}

pub(in crate::commands::supervisor_runtime) async fn correct(
    agent: &Agent,
    worktree: &Path,
    dir: &Path,
    incident: &Incident,
    prompt: &str,
    mut original: Result<Response>,
) -> Result<Response> {
    let problems = match &original {
        Ok(response) => problems_for(response, incident),
        Err(e) => Err(MaccError::Validation(e.to_string())),
    };
    if matches!(&problems,Ok(v) if v.is_empty()) {
        return original;
    }
    let reason = match &problems {
        Ok(v) => format!("{v:?}"),
        Err(e) => e.to_string(),
    };
    let retry_dir = dir.join("protocol");
    super::super::report::write_json(
        &dir.join("protocol-error.json"),
        &serde_json::json!({"error":reason}),
    )?;
    let path = worktree.join(".macc/supervisor-diagnosis.json");
    let retry=async {
        remove_response(&path)?;
        let prompt=format!("{prompt}\nPROTOCOL CORRECTION ONLY. Read the original response at {:?}. Correct the JSON shape and incompatible actions for {reason}. Return the complete diagnosis to .macc/supervisor-diagnosis.json. Preserve evidence, task scope, every prerequisite and decision binding. Do not edit sources, run a repair, decide acceptance or repeat a review.",dir.join("diagnosis-response.raw"));
        agent.run(worktree,&prompt,dir,"diagnosis-protocol").await?;
        read_response(&path,&retry_dir,incident,&mut None)
    }.await;
    match (problems, retry) {
        (Ok(errors), Ok(corrected)) => {
            let response = original.as_mut().expect("parsed diagnosis");
            if let Err(error) = replace_invalid(response, corrected, &errors, incident) {
                tracing::warn!(%error,"Retaining original independent diagnosis groups");
            }
        }
        (Err(_), Ok(corrected)) if problems_for(&corrected, incident).is_ok() => {
            return Ok(corrected)
        }
        (Err(_), _) if incident.tasks.len() > 1 => {
            if let Some(response) =
                independent_source(agent, worktree, dir, incident, prompt).await?
            {
                return Ok(response);
            }
        }
        (Err(_), Ok(_)) => {}
        (_, Err(error)) => {
            tracing::warn!(%error,"Diagnosis correction failed; retaining independent groups")
        }
    }
    original
}

/// An unreadable aggregate cannot authorize any action. Ask separately for
/// one independently repairable root, keeping the other roots blocked.
async fn independent_source(
    agent: &Agent,
    worktree: &Path,
    dir: &Path,
    incident: &Incident,
    prompt: &str,
) -> Result<Option<Response>> {
    let path = worktree.join(".macc/supervisor-diagnosis.json");
    for (i, task) in incident.tasks.iter().enumerate() {
        if !macc_core::supervisor::incident::repair_candidate(task)
            || super::super::scope::waiting(task)
            || incident
                .tasks
                .iter()
                .any(|other| task.dependencies.contains(&other.id))
        {
            continue;
        }
        let phase = format!("diagnosis-isolated-{i}");
        let single=format!("{prompt}\nISOLATED DIAGNOSIS. The combined response could not be decoded. Diagnose only {}. Return this single id. Other roots are read-only context. Only an independent source repair can proceed here.",task.id);
        remove_response(&path)?;
        agent.run(worktree, &single, dir, &phase).await?;
        let Ok(mut response) = read_response(&path, &dir.join(phase), incident, &mut None) else {
            continue;
        };
        let d = &mut response.diagnosis;
        if d.task_ids.as_slice() != [task.id.as_str()]
            || !d.repairable
            || d.requires_human
            || d.restart_only
            || d.macc_repair_required
            || !d.external_prerequisites.is_empty()
            || !matches!(group::split(response.resume_checks.clone(),&d.task_ids),Ok(g) if g.is_empty())
        {
            continue;
        }
        for other in &incident.tasks {
            if other.id != task.id && !d.related_task_ids.contains(&other.id) {
                d.related_task_ids.push(other.id.clone());
            }
        }
        d.summary
            .push_str(" Other incident roots remain deferred after a protocol error.");
        return Ok(Some(response));
    }
    Ok(None)
}

#[test]
fn scoped_retry_preserves_other_groups_and_rejects_omitted_checks() {
    let incident:Incident=serde_json::from_value(serde_json::json!({"id":"i","run_id":"r","epoch":1,"reason":"blocked","tasks":[{"id":"A"},{"id":"B"}],"recent_events":[]})).unwrap();
    let parse = |checks: Value| {
        serde_json::from_value::<Response>(serde_json::json!({"summary":"x","task_ids":["A","B"],"repairable":true,"resume_checks":checks})).unwrap()
    };
    let mut original = parse(
        serde_json::json!([{"task_id":"A","resolution":"human"},{"task_id":"B","action":"request_resume"}]),
    );
    let errors = problems_for(&original, &incident).unwrap();
    assert_eq!(errors.len(), 1);
    replace_invalid(
        &mut original,
        parse(serde_json::json!([])),
        &errors,
        &incident,
    )
    .unwrap();
    assert_eq!(problems_for(&original, &incident).unwrap().len(), 1);
    replace_invalid(&mut original,parse(serde_json::json!([{"task_id":"A","category":"external_action","classification":{"resolution":"external","verification":"manual"},"target":"service","phase":"dev","criterion":"Service available"}])),&errors,&incident).unwrap();
    assert!(problems_for(&original, &incident).unwrap().is_empty());
    assert_eq!(original.resume_checks[1]["action"], "request_resume");
}

#[test]
fn incomplete_acceptance_gets_a_protocol_retry_for_an_exact_question() {
    let incident: Incident = serde_json::from_value(serde_json::json!({
        "id":"i","run_id":"r","epoch":1,"reason":"blocked","recent_events":[],
        "tasks":[{"id":"A","state":"blocked","task_runtime":{"last_error_code":"E902","completion_kind":"error_with_changes"}}]
    })).unwrap();
    let parse = |checks: Value| {
        serde_json::from_value::<Response>(serde_json::json!({
        "summary":"Owner input and an unrelated UI defect","task_ids":["A"],"repairable":true,"requires_human":true,"resume_checks":checks
    })).unwrap()
    };
    let revised = serde_json::json!([{"task_id":"A","action":"request_owner_decision","topic":"expiry",
        "question":"Who may change expiry?","context":"Two actors are eligible","investigated":["Read the spec"],
        "recommendation":"Keep current limits","independent_repair":{"description":"Fix input focus","paths":["src/input.ts"]}}]);
    for initial in [
        serde_json::json!([]),
        serde_json::json!([{"task_id":"A","phase":"dev","category":"external_action","criterion":"Complete all acceptance","target":"delivery"}]),
    ] {
        let mut original = parse(initial);
        let errors = problems_for(&original, &incident).unwrap();
        assert_eq!(errors.len(), 1);
        replace_invalid(&mut original, parse(revised.clone()), &errors, &incident).unwrap();
        assert!(problems_for(&original, &incident).unwrap().is_empty());
        assert_eq!(original.resume_checks, revised);
    }
    let mut invalid = revised;
    invalid[0]["independent_repair"]["paths"] = serde_json::json!(["../escape"]);
    assert_eq!(problems_for(&parse(invalid), &incident).unwrap().len(), 1);
}
