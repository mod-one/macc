use super::*;
use serde_json::json;

#[cfg(target_os = "linux")]
mod liveness_tests;

fn job(status: &str) -> SupervisedResponse {
    serde_json::from_value(json!({
        "id":"response-1", "plan_id":"plan-1", "decision_id":"decision-1", "answer_version":2,
        "status":status,"recorded_at":"2026-12-03T21:00:00Z", "delivered_at":null,
        "acknowledged_at":null,"applied_at":null,"interpretation":"", "detail":"The operator message is retained",
        "proposal_decision_id":null,"policy_digest":"policy", "context_digest":null,"prompt_digest":null,
        "owner":"supervisor-1","lease_until":0,"attempts":1,"legacy":false,"proposal":null,
        "original":{"id":"decision-1","plan_id":"plan-1","version":2,"status":"awaiting_supervisor",
            "request":{"idempotency_key":"q1","task_id":"CORE", "question":"Which environment?", "affected_tasks":["CORE","CHILD"]},
            "effective_risk":"high","resolution":null,"created_at":"2026-12-03T21:00:00Z","subject_digest":"subject"}
    })).unwrap()
}

#[test]
fn queued_processing_applying_and_blocked_responses_are_not_repair_tasks() {
    for status in [
        "queued",
        "processing",
        "applying",
        "awaiting_approval",
        "failed",
        "blocked",
    ] {
        let job = job(status);
        assert!(visible(&job));
        let live = from_job(&job, None, None, None);
        assert_eq!(live.kind, SupervisorWorkKind::Response);
        assert_eq!(live.job_id.as_deref(), Some("response-1"));
        assert_eq!(live.subject(), "response CHILD, CORE");
        assert!(live.visible(true));
        assert!(!live.active, "saved job status alone cannot prove activity");
        assert!(live.spawned_at.is_none());
        assert!(live.prompt_delivered_at.is_none());
        assert!(live.last_heartbeat.is_none());
    }
    assert!(!visible(&job("applied")));
    assert!(!visible(&job("superseded")));
    let mut retained = job("no_change");
    retained.proposal = Some(
        serde_json::from_value(json!({
            "action":"keep_blocked","interpretation":"Check the device","acknowledgement":"digest"
        }))
        .unwrap(),
    );
    assert!(!visible(&retained));
}

#[test]
fn heartbeat_is_not_delivery_acknowledgement_or_success() {
    let job = job("processing");
    let mut agent =
        json!({"phase":"response","state":"running", "observed_at":"2026-12-03T21:01:00Z"});
    let live = from_job(&job, None, Some(&agent), None);
    assert_eq!(live.status, "interrupted");
    assert!(live.prompt_delivered_at.is_none());
    agent["spawned_at"] = json!("2026-12-03T21:00:01Z");
    agent["prompt_delivered_at"] = json!("2026-12-03T21:00:02Z");
    let live = from_job(&job, None, Some(&agent), None);
    assert!(
        !live.active,
        "a saved running heartbeat cannot verify a process"
    );
    assert_eq!(live.status, "interrupted");
    assert!(!live.active);
    assert!(live.visible(true));
}

#[test]
fn applied_effects_with_blocked_resume_keep_the_row_without_claiming_activity() {
    let mut job = job("applied");
    job.resume = vec![crate::coordinator::decisions::ResponseResume {
        task_id: "CORE".into(),
        plan_id: job.plan_id.clone(),
        graph_version: 2,
        status: "needs_review".into(),
        reason: Some("Review preserved worker changes".into()),
        ..Default::default()
    }];
    assert!(visible(&job));
    let live = from_job(&job, None, None, None);
    assert_eq!(live.status, "resume_needs_review");
    assert!(live.visible(true));
    assert!(!live.active);
    assert_eq!(
        live.activity.as_deref(),
        Some("Recorded resume issue. Current launch impact unverified")
    );
    assert!(live.reason.unwrap().contains("CORE: Review"));
    job.resume[0].status = "context_acknowledged".into();
    assert!(!visible(&job));
}

#[test]
fn activity_of_a_previous_attempt_is_not_reused() {
    let tmp = tempfile::tempdir().unwrap();
    let mut job = job("processing");
    let record = ResponseActivity {
        job_id: job.id.clone(),
        attempt: 1,
        owner: "supervisor-1".into(),
        supervisor: None,
        phase: "preparing".into(),
        started_at: job.recorded_at.clone(),
        phase_started_at: job.recorded_at.clone(),
        tool: "fake".into(),
        model: "test".into(),
        effort: "low".into(),
        log_dir: tmp.path().join("logs"),
        worktree: None,
    };
    record.write(tmp.path()).unwrap();
    assert!(ResponseActivity::read(tmp.path(), &job).unwrap().is_some());
    job.attempts = 2;
    assert!(ResponseActivity::read(tmp.path(), &job).unwrap().is_none());
    job.attempts = 1;
    job.owner = Some("other-owner".into());
    assert!(ResponseActivity::read(tmp.path(), &job).unwrap().is_none());
}

#[test]
fn live_read_does_not_create_a_lock_or_store() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = ProjectPaths::from_root(tmp.path());
    assert!(super::super::load(&paths).is_none());
    assert!(!tmp.path().join(".macc").exists());
}

fn persist_job(root: &std::path::Path, job: &SupervisedResponse) {
    use rusqlite::OptionalExtension;
    let store = Store::open(root).unwrap();
    let mut db = rusqlite::Connection::open(&store.path).unwrap();
    let tx = db.transaction().unwrap();
    let payload = serde_json::to_string(job).unwrap();
    let previous: String = tx
        .query_row(
            "SELECT hash FROM events ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
        .unwrap_or_default();
    let kind = "supervisor.response";
    let hash =
        crate::coordinator::decisions::digest(&json!([job.plan_id, kind, payload, previous]));
    tx.execute(
        "INSERT INTO metadata(key,value) VALUES(?1,?2)",
        rusqlite::params![format!("supervisor-response:{}", job.id), payload],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO events(plan_id,kind,payload,previous_hash,hash) VALUES(?1,?2,?3,?4,?5)",
        rusqlite::params![job.plan_id, kind, payload, previous, hash],
    )
    .unwrap();
    tx.commit().unwrap();
    store.verify().unwrap();
}

#[test]
fn a_response_remains_visible_without_a_repair_report_and_after_reload() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(tmp.path())
        .status()
        .unwrap()
        .success());
    let paths = ProjectPaths::from_root(tmp.path());
    let job = job("queued");
    persist_job(tmp.path(), &job);
    let live = super::super::load(&paths).unwrap();
    assert_eq!(live.status, "queued");
    assert_eq!(super::super::load(&paths), Some(live));
    assert!(!paths.root.join(".macc/state/supervisor.lock").exists());
    assert!(!paths.root.join(".macc/log/supervisor/latest.json").exists());
}

#[test]
fn response_selection_does_not_hide_an_active_repair_behind_a_failed_job() {
    let response = from_job(&job("failed"), None, None, None);
    let repair = super::super::from_report(
        &json!({"intervention":{"status":"repairing","incident":{"id":"repair-1"}}}),
        true,
    )
    .unwrap();
    assert_eq!(
        super::super::select(Some(response), Some(repair.clone())),
        Some(repair.clone())
    );
    let response = from_job(&job("processing"), None, None, None);
    assert_eq!(
        super::super::select(Some(response), Some(repair.clone())),
        Some(repair)
    );
}

#[test]
fn active_plan_blocker_precedes_unrelated_or_ready_responses() {
    let mut blocked = job("applied");
    blocked.resume = vec![crate::coordinator::decisions::ResponseResume {
        task_id: "CHILD".into(),
        plan_id: blocked.plan_id.clone(),
        status: "blocked".into(),
        ..Default::default()
    }];
    let mut other = blocked.clone();
    other.plan_id = "another".into();
    other.resume[0].plan_id = other.plan_id.clone();
    other.recorded_at = "2026-12-05".into();
    let mut ready = blocked.clone();
    ready.recorded_at = "2026-12-06".into();
    ready.resume[0].status = "ready".into();
    let jobs = [blocked, other, ready];
    let selected = select(&jobs, Some("plan-1")).unwrap();
    assert_eq!(selected.plan_id, "plan-1");
    assert_eq!(from_job(selected, None, None, None).task_ids, vec!["CHILD"]);
    assert_eq!(resume::pending(selected).unwrap().status, "blocked");
}

#[test]
fn response_readiness_does_not_hide_a_newer_operational_stop() {
    let mut response = from_job(&job("failed"), None, None, None);
    response.status = "resume_ready".into();
    response.phase_started_at = Some("2026-12-30T12:00:00Z".into());
    let mut stop = super::super::from_report(
        &json!({"intervention":{"status":"escalated","incident":{"id":"repair-1"}}}),
        true,
    )
    .unwrap();
    stop.phase_started_at = Some("2026-12-31T02:23:00Z".into());
    assert_eq!(
        super::super::select(Some(response.clone()), Some(stop.clone())),
        Some(stop.clone())
    );
    stop.phase_started_at = Some("2026-12-29T02:23:00Z".into());
    assert_eq!(
        super::super::select(Some(response.clone()), Some(stop)),
        Some(response)
    );
}
