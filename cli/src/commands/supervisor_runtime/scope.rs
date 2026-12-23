//! Keep independent waits out of source repair and restart authorization.
use macc_core::{
    coordinator::{model::Task, phase_diagnostics, resume_check::Category},
    supervisor::incident::{self, Incident},
};

pub(super) fn waiting(t: &Task) -> bool {
    t.is_human_approval_gate()
        || t.blocked_on_external.is_some()
        || phase_diagnostics::decision_wait_id(t).is_some()
        || t.task_runtime.extra.contains_key("diagnostic_delivery")
        || t.task_runtime.last_error_origin.as_deref() == Some("review_budget")
        || phase_diagnostics::compliance_block(t).is_some_and(|b| {
            b.needs_human_review() || b.findings.iter().any(|f| f.status == "protocol_error")
        })
        || t.task_runtime
            .resume_checks
            .iter()
            .any(|r| r.category != Category::ReviewCorrection)
        || t.task_runtime.last_error_code.as_deref() == Some("E905")
}

/// Return a narrower scope only when there is something to run. A pure
/// waiting incident still needs its own diagnosis and observation proposals.
pub(super) fn separate(
    incident: &mut Incident,
    mut parked: std::collections::BTreeSet<String>,
) -> Vec<String> {
    for task in &incident.tasks {
        if waiting(task) {
            parked.insert(task.id.clone());
        }
    }
    include_dependants(incident, &mut parked);
    if parked.is_empty()
        || !incident
            .tasks
            .iter()
            .any(|t| !parked.contains(&t.id) && incident::repair_candidate(t))
    {
        return Vec::new();
    }
    incident.tasks.retain(|t| !parked.contains(&t.id));
    parked.into_iter().collect()
}

pub(super) fn include_dependants(
    incident: &Incident,
    parked: &mut std::collections::BTreeSet<String>,
) {
    loop {
        let n = parked.len();
        for t in &incident.tasks {
            if t.dependencies.iter().any(|id| parked.contains(id)) {
                parked.insert(t.id.clone());
            }
        }
        if parked.len() == n {
            break;
        }
    }
}

#[test]
fn separate_independent_work_only() {
    let mut incident:Incident=serde_json::from_value(serde_json::json!({"id":"i","run_id":"r","epoch":1,"reason":"blocked","recent_events":[],"tasks":[
        {"id":"A","state":"blocked","task_runtime":{"decision_wait":"device"}},
        {"id":"B","state":"changes_requested"},
        {"id":"C","state":"blocked","dependencies":["A"]}
    ]})).unwrap();
    assert_eq!(separate(&mut incident, Default::default()), ["A", "C"]);
    assert_eq!(incident.tasks.len(), 1);
    assert_eq!(incident.tasks[0].id, "B");
}
