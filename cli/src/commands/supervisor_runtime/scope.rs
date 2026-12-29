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

/// Prefer an independent source repair over a restart. Keep the restart
/// targets intact when there is no other root to repair.
pub(super) fn defer_restarts(
    root: &std::path::Path,
    incident: &mut Incident,
    published: &[String],
) -> Vec<String> {
    let parked = incident
        .tasks
        .iter()
        .filter(|t| {
            published.contains(&t.id)
                || incident::in_flight_phase(t)
                || phase_diagnostics::context_refresh_blocked(t)
                || phase_diagnostics::checkpoint_drift(t)
                || t.task_runtime.last_error_origin.as_deref() == Some("retained_checkout")
                || super::checkpoint_recovery::native_retry(root, t)
        })
        .map(|t| t.id.clone())
        .collect();
    separate(incident, parked)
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

#[test]
fn published_owner_and_queued_correction_do_not_preempt_an_independent_repair() {
    let mut incident: Incident = serde_json::from_value(serde_json::json!({
        "id":"i","run_id":"r","epoch":1,"reason":"blocked","recent_events":[],
        "tasks":[
            {"id":"published","state":"blocked","task_runtime":{"last_error_code":"E902"}},
            {"id":"fix","state":"changes_requested"},
            {"id":"child","state":"blocked","dependencies":["published"]},
            {"id":"grandchild","state":"blocked","dependencies":["child"]},
            {"id":"checkpoint","state":"blocked","task_runtime":{
                "last_error_code":"E903","last_error_origin":"decision_context_refresh",
                "decision_wait":"context_refresh","last_error_message":"DM_STALE: checkpoint"}},
            {"id":"repair","state":"blocked","task_runtime":{"last_error_code":"E902"}}
        ]
    }))
    .unwrap();
    let published = ["published".to_owned()];
    let mut restart_only = incident.clone();
    restart_only.tasks.retain(|t| t.id != "repair");
    assert!(defer_restarts(std::path::Path::new("."), &mut restart_only, &published).is_empty());
    assert_eq!(restart_only.tasks.len(), 5);
    assert_eq!(
        defer_restarts(std::path::Path::new("."), &mut incident, &published),
        ["checkpoint", "child", "fix", "grandchild", "published"]
    );
    assert_eq!(incident.tasks.len(), 1);
    assert_eq!(incident.tasks[0].id, "repair");
}
