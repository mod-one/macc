//! Bind supervisor-authored proposals to MACC's pre-diagnosis snapshot.
mod group;
mod protocol;
use super::repair::{scope_diagnosis, Diagnosis};
use macc_core::{
    config::CoordinatorConfig,
    coordinator::resume_check::{Category, DiagnosisSnapshot, Proposal},
    supervisor::incident::Incident,
    MaccError, Result,
};
pub(super) use protocol::correct;
use serde::Deserialize;
use std::path::Path;

pub(super) fn recorded_wait(
    root: &Path,
    config: Option<&CoordinatorConfig>,
    incident: &Incident,
) -> Option<Diagnosis> {
    if incident.tasks.is_empty()
        || incident
            .tasks
            .iter()
            .any(|t| t.task_runtime.resume_checks.is_empty())
    {
        return None;
    }
    let prd = macc_core::prd_queue::active_path(root, config, None).ok()?;
    let mut ids = std::collections::BTreeMap::new();
    let mut conditions = Vec::new();
    for task in &incident.tasks {
        let checks = macc_core::coordinator::resume_check::waiting_checks(root, &prd, task)?;
        ids.insert(
            task.id.clone(),
            checks.iter().map(|c| c.id.clone()).collect(),
        );
        for check in checks {
            let detail = check
                .last
                .as_ref()
                .map_or(check.criterion.as_str(), |r| r.detail.as_str());
            conditions.push(format!(
                "{} ({} · {}): {detail}",
                task.id,
                check.phase,
                check.classification()
            ));
        }
    }
    Some(Diagnosis {
        summary: format!(
            "{}. The supervisor will recheck these conditions. A manual start also rechecks them.",
            conditions.join("; ")
        ),
        task_ids: ids.keys().cloned().collect(),
        owner_wait: None,
        resume_check_ids: ids,
        repairable: false,
        requires_human: false,
        restart_only: false,
        retry_at: None,
        unavailable_tool: None,
        related_task_ids: vec![],
        macc_findings: vec![],
        macc_repair_required: false,
        external_prerequisites: vec![],
    })
}

#[derive(Deserialize)]
pub(super) struct Response {
    #[serde(flatten)]
    diagnosis: Diagnosis,
    #[serde(default)]
    resume_checks: serde_json::Value,
}

pub(super) fn deserialize_ids<'de, D>(
    deserializer: D,
) -> std::result::Result<std::collections::BTreeMap<String, Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Ids {
        Many(Vec<String>),
        One(String),
    }
    let values = std::collections::BTreeMap::<String, Ids>::deserialize(deserializer)?;
    Ok(values
        .into_iter()
        .map(|(key, value)| {
            (
                key,
                match value {
                    Ids::Many(ids) => ids,
                    Ids::One(id) => vec![id],
                },
            )
        })
        .collect())
}

/// Preserve bytes before parsing, and the usable diagnostic before validating
/// recovery instructions. A malformed proposal must not erase the root cause.
pub(super) fn read_response(
    path: &Path,
    dir: &Path,
    incident: &Incident,
    retained: &mut Option<Diagnosis>,
) -> Result<Response> {
    std::fs::create_dir_all(dir).map_err(|e| super::io(dir, e))?;
    let raw = std::fs::read(path).map_err(|e| super::io(path, e))?;
    let raw_path = dir.join("diagnosis-response.raw");
    macc_core::atomic_write(&macc_core::ProjectPaths::from_root(dir), &raw_path, &raw)?;
    *retained = Some(Diagnosis {
        summary: format!(
            "Supervisor diagnostic response is invalid; exact response retained at {}",
            raw_path.display()
        ),
        requires_human: true,
        task_ids: incident.tasks.iter().map(|t| t.id.clone()).collect(),
        ..Default::default()
    });
    let mut value: serde_json::Value = serde_json::from_slice(&raw).map_err(|e| {
        MaccError::Validation(format!(
            "Supervisor diagnosis is invalid: {e}; exact response retained at {}",
            raw_path.display()
        ))
    })?;
    if let Some(summary) = value.get("summary").and_then(serde_json::Value::as_str) {
        retained.as_mut().expect("retained raw response").summary = summary.to_owned();
    }
    // Issued packet IDs are MACC authority, not model-authored instructions.
    if let Some(object) = value.as_object_mut() {
        object.remove("resume_check_ids");
        object.remove("owner_wait");
    }
    let mut diagnosis: Diagnosis = serde_json::from_value(value.clone()).map_err(|e| {
        MaccError::Validation(format!(
            "Supervisor diagnosis is invalid: {e}; exact response retained at {}",
            raw_path.display()
        ))
    })?;
    super::report::write_json(
        &dir.join("diagnosis-parsed.json"),
        &serde_json::to_value(&diagnosis).map_err(|e| MaccError::Validation(e.to_string()))?,
    )?;
    scope_diagnosis(&mut diagnosis, incident);
    *retained = Some(diagnosis.clone());
    Ok(Response {
        diagnosis,
        resume_checks: value.get("resume_checks").cloned().unwrap_or_default(),
    })
}

impl Response {
    pub(super) fn repeated_answers(
        &self,
        root: &Path,
        incident: &Incident,
    ) -> Result<Vec<macc_core::coordinator::decisions::Decision>> {
        let groups = group::split(self.resume_checks.clone(), &self.diagnosis.task_ids)?;
        let questions = groups
            .into_iter()
            .filter_map(|(id, values)| {
                let task = incident.tasks.iter().find(|t| t.id == id)?;
                match group::parse(task, values).ok()? {
                    group::Group::Owner(q, _) => Some(q),
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        if questions.is_empty() || !macc_core::coordinator::decisions::policy(root)?.enabled {
            return Ok(vec![]);
        }
        let (store, plan) = macc_core::coordinator::decisions::active_plan(root)?;
        let mut answers = Vec::new();
        for question in questions {
            if let Some(answer) = store
                .applicable_owner_answers(&plan, &question.task_id)?
                .into_iter()
                .find(|d| question.matches_answer(d))
            {
                answers.push(answer);
            }
        }
        Ok(answers)
    }

    pub(super) fn bind(
        self,
        bindings: &DiagnosisSnapshot,
        root: &Path,
        config: Option<&CoordinatorConfig>,
        incident: &Incident,
    ) -> Result<Diagnosis> {
        let Self {
            mut diagnosis,
            resume_checks,
        } = self;
        diagnosis.resume_check_ids.clear();
        diagnosis.owner_wait = None;
        scope_diagnosis(&mut diagnosis, incident);
        let groups = group::split(resume_checks, &diagnosis.task_ids)?;
        if groups.is_empty() {
            return Ok(diagnosis);
        }
        let mut accepted = Vec::new();
        let mut questions = Vec::new();
        let mut answered = std::collections::BTreeSet::new();
        let mut rejected = std::collections::BTreeSet::new();
        for (id, group) in groups {
            let task = incident
                .tasks
                .iter()
                .find(|t| t.id == id)
                .expect("scoped diagnosis");
            match group::register(bindings, root, config, task, group) {
                Ok(group::Registered::Checks(entries)) => accepted.extend(entries),
                Ok(group::Registered::Owner(wait)) => questions.push(wait),
                Ok(group::Registered::Answered(decision)) => {
                    diagnosis.summary.push_str(&format!(
                        " {id} already has owner decision {} v{}. Keep the retained work until native recovery or a fresh diagnosis establishes the next action.",
                        decision.id, decision.version
                    ));
                    answered.insert(id);
                }
                Err(error) => {
                    diagnosis
                        .summary
                        .push_str(&format!(" {id}: recovery withheld ({error})."));
                    rejected.insert(id);
                }
            }
        }
        if !rejected.is_empty() {
            super::scope::include_dependants(incident, &mut rejected);
            diagnosis.task_ids.retain(|id| !rejected.contains(id));
            diagnosis.related_task_ids.extend(rejected);
            if diagnosis.task_ids.is_empty() {
                return Err(MaccError::Validation(diagnosis.summary));
            }
        }
        if !answered.is_empty() {
            // A duplicate neither grants retry authority nor invalidates other roots.
            let mut parked = answered.clone();
            super::scope::include_dependants(incident, &mut parked);
            diagnosis.task_ids.retain(|id| !parked.contains(id));
            diagnosis.related_task_ids.extend(parked);
            if diagnosis.task_ids.is_empty() {
                if let Some(mut native) =
                    super::owner_wait::resume_after_publication(root, incident)?
                {
                    native.task_ids.retain(|id| answered.contains(id));
                    if !native.task_ids.is_empty()
                        && diagnosis.external_prerequisites.is_empty()
                        && !diagnosis.macc_repair_required
                    {
                        return Ok(native);
                    }
                }
                diagnosis.restart_only = false;
                diagnosis.repairable = false;
                diagnosis.requires_human = !diagnosis.external_prerequisites.is_empty();
            } else if diagnosis.repairable && diagnosis.external_prerequisites.is_empty() {
                diagnosis.requires_human = false;
            }
        }
        accepted.retain(|(proposal, _)| diagnosis.task_ids.contains(&proposal.task_id));
        questions.retain(|q| diagnosis.task_ids.contains(&q.task_id));
        let (resume_checks, ids): (Vec<_>, Vec<_>) = accepted.into_iter().unzip();
        // Do not wait for an operator restart after a successful diagnosis.
        if resume_checks
            .iter()
            .any(|p| p.category == Category::TechnicalCondition)
        {
            if let Err(error) =
                macc_core::coordinator::resume_check::replay_after_responses(root, config)
            {
                tracing::warn!(%error,"Deferred newly registered resume checks");
            }
        }
        if !resume_checks.is_empty() {
            route_registered(&mut diagnosis, incident, &resume_checks, ids);
        }
        if !questions.is_empty() {
            super::owner_wait::route(&mut diagnosis, questions, incident);
        }
        Ok(diagnosis)
    }
}

fn route_registered(
    diagnosis: &mut Diagnosis,
    incident: &Incident,
    resume_checks: &[Proposal],
    ids: Vec<String>,
) {
    let global_constraints = diagnosis.external_prerequisites.len();
    let mut corrections = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (proposal, id) in resume_checks.iter().zip(ids) {
        if !seen.insert(id.clone()) {
            continue;
        }
        let note = match proposal.category {
            Category::TechnicalCondition => {
                let note = format!(
                    "{}: {}. MACC will check {} and resume {} when ready ({}).",
                    proposal.task_id, proposal.criterion, proposal.target, proposal.phase, id
                );
                let ids = diagnosis
                    .resume_check_ids
                    .entry(proposal.task_id.clone())
                    .or_default();
                if !ids.contains(&id) {
                    ids.push(id);
                }
                note
            }
            Category::ReviewCorrection => {
                if resume_checks
                    .iter()
                    .filter(|p| p.task_id == proposal.task_id)
                    .all(|p| p.category == Category::ReviewCorrection)
                    && incident
                        .tasks
                        .iter()
                        .any(|t| t.id == proposal.task_id && t.state == "changes_requested")
                {
                    if !corrections.contains(&proposal.task_id) {
                        corrections.push(proposal.task_id.clone());
                    }
                } else {
                    diagnosis.external_prerequisites.push(format!("{}: native correction is still required; an observation cannot approve review findings", proposal.task_id));
                }
                format!(
                    "{}: address the review findings in the retained correction workflow: {}",
                    proposal.task_id, proposal.criterion
                )
            }
            category => {
                let note = format!(
                    "{}: {} — {}",
                    proposal.task_id,
                    category.label(),
                    proposal.criterion
                );
                diagnosis.external_prerequisites.push(note.clone());
                note
            }
        };
        let classification = proposal
            .classification
            .unwrap_or_else(|| proposal.category.classification());
        diagnosis
            .summary
            .push_str(&format!(" {note} ({classification})"));
    }
    // A restart or source repair for another incident root must never requeue a checked task.
    if diagnosis
        .task_ids
        .iter()
        .all(|id| resume_checks.iter().any(|p| p.task_id == *id))
    {
        diagnosis.repairable = false;
        diagnosis.restart_only = !corrections.is_empty() && global_constraints == 0;
        if diagnosis.restart_only {
            diagnosis
                .external_prerequisites
                .truncate(global_constraints);
            diagnosis.related_task_ids.extend(
                diagnosis
                    .task_ids
                    .iter()
                    .filter(|id| !corrections.contains(id))
                    .cloned(),
            );
            diagnosis.task_ids = corrections;
        }
        // The resolver may be a human while verification is fully automatic.
        diagnosis.requires_human = false;
        diagnosis.requires_human = !diagnosis.restart_only && !diagnosis.waiting_for_checks();
    } else {
        // Per-task waits remain in the summary and registry. Pre-existing
        // unscoped requirements still fence the remaining source repair.
        diagnosis
            .external_prerequisites
            .truncate(global_constraints);
        for p in resume_checks {
            if !diagnosis.related_task_ids.contains(&p.task_id) {
                diagnosis.related_task_ids.push(p.task_id.clone());
            }
        }
        diagnosis
            .task_ids
            .retain(|id| !resume_checks.iter().any(|p| p.task_id == *id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn incident() -> Incident {
        serde_json::from_value(json!({
            "id":"run-1","epoch":1,"run_id":"run","reason":"Stopped",
            "tasks":[{"id":"ROOT","state":"blocked"}],"recent_events":[]
        }))
        .unwrap()
    }

    #[test]
    fn malformed_proposals_preserve_the_full_diagnosis_before_binding() {
        let incident = incident();
        for proposals in [
            json!([{"task_id":"ROOT","category":"unknown"}]),
            json!({"invalid":"array required"}),
            json!([{"task_id":"OUTSIDE","phase":"dev","category":"human_approval","target":"owner","criterion":"Approval required"}]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("response.json");
            let raw =
                json!({"summary":"Pinned CGUI commits missing; Windows verification deferred",
                    "repairable":false,"requires_human":true,"task_ids":["ROOT"],
                    "macc_findings":["Do not replace an operator instruction with proof"],
                    "external_prerequisites":["Unsupported desktop"],"resume_checks":proposals,
                    "resume_check_ids":{"ROOT":"model-must-not-authorize-this"}
                })
                .to_string();
            std::fs::write(&path, &raw).unwrap();
            let mut retained = None;
            let response = read_response(&path, dir.path(), &incident, &mut retained).unwrap();
            let snapshot = DiagnosisSnapshot::capture(dir.path(), None, &incident.tasks);
            assert!(response
                .bind(&snapshot, dir.path(), None, &incident)
                .is_err());
            let diagnosis = retained.unwrap();
            assert_eq!(
                diagnosis.summary,
                "Pinned CGUI commits missing; Windows verification deferred"
            );
            assert_eq!(
                diagnosis.macc_findings,
                ["Do not replace an operator instruction with proof"]
            );
            assert_eq!(diagnosis.external_prerequisites, ["Unsupported desktop"]);
            assert!(diagnosis.resume_check_ids.is_empty());
            assert_eq!(
                std::fs::read_to_string(dir.path().join("diagnosis-response.raw")).unwrap(),
                raw
            );
            assert!(dir.path().join("diagnosis-parsed.json").exists());
        }
    }

    #[test]
    fn invalid_json_or_diagnostic_types_remain_inspectable_without_repair_authority() {
        for raw in [
            "{\"summary\":\"Truncated diagnostic\"",
            "{\"summary\":\"Original explanation\",\"repairable\":\"not a boolean\"}",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("response.json");
            std::fs::write(&path, raw).unwrap();
            let mut retained = None;
            assert!(read_response(&path, dir.path(), &incident(), &mut retained).is_err());
            assert_eq!(
                std::fs::read_to_string(dir.path().join("diagnosis-response.raw")).unwrap(),
                raw
            );
            let diagnosis = retained.unwrap();
            assert!(diagnosis.requires_human);
            assert!(!diagnosis.repairable);
            assert!(!diagnosis.restart_only);
            assert!(diagnosis.resume_check_ids.is_empty());
            if raw.contains("Original explanation") {
                assert_eq!(diagnosis.summary, "Original explanation");
            }
        }
    }

    #[test]
    fn legacy_ids_are_read_as_lists_and_multiple_checks_are_not_overwritten() {
        let mut diagnosis: Diagnosis = serde_json::from_value(json!({
            "summary":"Waiting","repairable":false,"task_ids":["ROOT"],"resume_check_ids":{"ROOT":"legacy-id"}
        })).unwrap();
        assert_eq!(diagnosis.resume_check_ids["ROOT"], ["legacy-id"]);
        assert_eq!(
            serde_json::to_value(&diagnosis).unwrap()["resume_check_ids"]["ROOT"],
            json!(["legacy-id"])
        );
        diagnosis.resume_check_ids.clear();
        let checks: Vec<Proposal> = serde_json::from_value(json!([
            {"task_id":"ROOT","phase":"dev","category":"technical_condition","criterion":"CI report","target":"staging"},
            {"task_id":"ROOT","phase":"dev","category":"technical_condition","criterion":"Device report","target":"desktop"}
        ])).unwrap();
        route_registered(
            &mut diagnosis,
            &incident(),
            &checks,
            vec!["ci".into(), "desktop".into()],
        );
        assert_eq!(diagnosis.resume_check_ids["ROOT"], ["ci", "desktop"]);
        assert!(diagnosis.waiting_for_checks());
        assert!(!diagnosis.restart_only);
        let mut approval = checks[1].clone();
        approval.category = Category::HumanApproval;
        route_registered(
            &mut diagnosis,
            &incident(),
            &[approval],
            vec!["vote".into()],
        );
        assert!(!diagnosis.waiting_for_checks());
        assert!(diagnosis.requires_human);
        assert!(!diagnosis.restart_only);
    }

    #[test]
    fn only_a_pending_native_correction_can_restart_alongside_a_technical_wait() {
        for (state, authorized) in [("changes_requested", true), ("blocked", false)] {
            let incident: Incident = serde_json::from_value(json!({
                "id":"run-1","epoch":1,"run_id":"run","reason":"Stopped",
                "tasks":[{"id":"FIX","state":state},{"id":"DEVICE","state":"blocked"}],
                "recent_events":[]
            }))
            .unwrap();
            let mut diagnosis: Diagnosis = serde_json::from_value(json!({
                "summary":"Two prerequisites","repairable":true,"task_ids":["FIX","DEVICE"]
            }))
            .unwrap();
            let checks: Vec<Proposal> = serde_json::from_value(json!([
                {"task_id":"FIX","phase":"fix","category":"review_correction","criterion":"Address review","target":"worker-01"},
                {"task_id":"DEVICE","phase":"dev","category":"technical_condition","criterion":"Reserved device connected","target":"device-02"}
            ])).unwrap();
            route_registered(
                &mut diagnosis,
                &incident,
                &checks,
                vec!["fix-note".into(), "device-check".into()],
            );
            assert_eq!(diagnosis.restart_only, authorized);
            assert!(!diagnosis.repairable);
            assert_eq!(diagnosis.requires_human, !authorized);
            assert_eq!(diagnosis.external_prerequisites.is_empty(), authorized);
            if authorized {
                assert_eq!(diagnosis.task_ids, ["FIX"]);
            }
        }
    }
}

#[test]
fn external_action_cannot_stop_an_independent_fix_or_be_requeued_with_it() {
    let incident:Incident=serde_json::from_value(serde_json::json!({"id":"i","run_id":"run","epoch":1,"reason":"blocked","tasks":[{"id":"FIX","state":"changes_requested"},{"id":"DEVICE","state":"blocked"}],"recent_events":[]})).unwrap();
    let mut diagnosis = Diagnosis {
        task_ids: vec!["FIX".into(), "DEVICE".into()],
        ..Default::default()
    };
    let checks:Vec<Proposal>=serde_json::from_value(serde_json::json!([
        {"task_id":"FIX","phase":"fix","category":"review_correction","criterion":"Fix","target":"worker"},
        {"task_id":"DEVICE","phase":"dev","category":"external_action","criterion":"Unlock","target":"phone"}
    ])).unwrap();
    route_registered(
        &mut diagnosis,
        &incident,
        &checks,
        vec!["one".into(), "two".into()],
    );
    assert_eq!(diagnosis.task_ids, ["FIX"]);
    assert_eq!(diagnosis.related_task_ids, ["DEVICE"]);
    assert!(diagnosis.restart_only);
    assert!(!diagnosis.requires_human);
    assert!(diagnosis.summary.contains("Unlock"));
}
