//! Passive OS process fixtures, never AI providers or production supervisors.
use super::*;
use crate::supervisor::{
    instance::Instance,
    live::response_activity::{ProcessObservation, SupervisorObservation},
};
use chrono::{DateTime, Utc};
use std::{
    path::Path,
    process::{Child, Command},
};

struct Process(Child);
impl Process {
    fn start() -> Self {
        Self(Command::new("sleep").arg("60").spawn().unwrap())
    }
    fn identity(&self) -> ProcessObservation {
        ProcessObservation::capture(self.0.id()).unwrap()
    }
    fn stop(&mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn instance(root: &Path, process: &Process) -> Instance {
    serde_json::from_value(
        json!({"project":root.canonicalize().unwrap(), "pid":process.0.id(),
        "generation":uuid::Uuid::new_v4(), "birth":process.identity().birth}),
    )
    .unwrap()
}

struct Fixture {
    root: tempfile::TempDir,
    supervisor: Process,
    provider: Process,
    instance: Instance,
    job: SupervisedResponse,
    activity: ResponseActivity,
    agent: Value,
    now: DateTime<Utc>,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let supervisor = Process::start();
        let provider = Process::start();
        let instance = instance(root.path(), &supervisor);
        let now: DateTime<Utc> = "2026-12-03T21:02:00Z".parse().unwrap();
        let mut job = job("processing");
        job.lease_until = now.timestamp() + 3600;
        let activity = ResponseActivity {
            job_id: job.id.clone(),
            attempt: job.attempts,
            owner: job.owner.clone().unwrap(),
            supervisor: Some(SupervisorObservation {
                instance: instance.clone(),
                process: supervisor.identity(),
            }),
            phase: "preparing".into(),
            started_at: "2026-12-03T21:01:00Z".into(),
            phase_started_at: now.to_rfc3339(),
            tool: "passive-test-process".into(),
            model: String::new(),
            effort: String::new(),
            log_dir: root.path().join("logs"),
            worktree: None,
        };
        let agent = json!({"phase":"response", "pid":provider.0.id(), "process_identity":provider.identity(),
            "state":"running", "observed_at":now.to_rfc3339(), "spawned_at":"2026-12-03T21:01:01Z",
            "prompt_delivered_at":"2026-12-03T21:01:02Z"});
        Self {
            root,
            supervisor,
            provider,
            instance,
            job,
            activity,
            agent,
            now,
        }
    }
    fn observe(&self) -> liveness::Observation {
        liveness::observe(
            &self.job,
            Some(&self.activity),
            Some(&self.agent),
            Some(&self.instance),
            self.now,
        )
    }
    fn persist(&self) -> ProjectPaths {
        let root = self.root.path();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
        persist_job(root, &self.job);
        self.activity.write(root).unwrap();
        std::fs::create_dir_all(&self.activity.log_dir).unwrap();
        std::fs::write(
            self.activity.log_dir.join("agent-status.json"),
            serde_json::to_vec(&self.agent).unwrap(),
        )
        .unwrap();
        self.register(&self.instance);
        ProjectPaths::from_root(root)
    }
    fn register(&self, instance: &Instance) {
        let state = self.root.path().join(".macc/state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("supervisor-instance.json"),
            serde_json::to_vec(instance).unwrap(),
        )
        .unwrap();
        std::fs::write(state.join("supervisor.pid"), instance.pid.to_string()).unwrap();
    }
}

#[test]
fn crash_then_restart_before_expiry_does_not_revive_the_old_invocation() {
    let mut f = Fixture::new();
    f.now = Utc::now();
    f.job.lease_until = f.now.timestamp() + 3600;
    f.activity.started_at = (f.now - chrono::Duration::minutes(1)).to_rfc3339();
    f.activity.phase_started_at = f.now.to_rfc3339();
    f.agent["observed_at"] = json!(f.now.to_rfc3339());
    f.agent["spawned_at"] = json!((f.now - chrono::Duration::seconds(50)).to_rfc3339());
    f.agent["prompt_delivered_at"] = json!((f.now - chrono::Duration::seconds(40)).to_rfc3339());
    assert_eq!(f.observe(), liveness::Observation::Active);
    let paths = f.persist();
    let initial = super::super::super::load(&paths).unwrap();
    assert!(initial.active);
    assert_eq!(initial.status, "analyzing");
    let db_path = Store::inspect_registered(&paths.root)
        .unwrap()
        .unwrap()
        .path;
    let original_db = std::fs::read(&db_path).unwrap();
    let original_agent = std::fs::read(f.activity.log_dir.join("agent-status.json")).unwrap();
    f.supervisor.stop();
    f.provider.stop();
    let replacement = Process::start();
    f.instance = instance(f.root.path(), &replacement);
    f.register(&f.instance);
    assert!(f.job.lease_until > f.now.timestamp());
    assert!(matches!(f.observe(), liveness::Observation::Interrupted(_)));
    let live = super::super::super::load(&paths).unwrap();
    assert!(live.running, "a replacement monitor exists");
    assert!(!live.active);
    assert_eq!(live.status, "interrupted");
    assert!(live
        .reason
        .unwrap()
        .contains("different or stopped supervisor instance"));
    assert_eq!(std::fs::read(db_path).unwrap(), original_db);
    assert_eq!(
        std::fs::read(f.activity.log_dir.join("agent-status.json")).unwrap(),
        original_agent
    );
    assert!(!paths.root.join(".macc/state/supervisor.lock").exists());
    assert!(!paths
        .root
        .join(".macc/state/supervisor-intervention.lock")
        .exists());
}

#[test]
fn provider_pid_reuse_is_detected_even_with_a_fresh_heartbeat() {
    let mut f = Fixture::new();
    assert_eq!(f.observe(), liveness::Observation::Active);
    // Same live PID, but the persisted birth belongs to a different incarnation.
    f.agent["process_identity"]["birth"] = json!("previous-process-birth");
    assert!(matches!(f.observe(), liveness::Observation::Interrupted(_)));
}

#[test]
fn supervisor_pid_reuse_or_a_new_generation_is_not_the_old_claimant() {
    let mut f = Fixture::new();
    f.activity.supervisor.as_mut().unwrap().process.birth = "previous-process-birth".into();
    assert!(matches!(f.observe(), liveness::Observation::Interrupted(_)));
    f.activity.supervisor.as_mut().unwrap().process = f.supervisor.identity();
    f.instance.generation = uuid::Uuid::new_v4();
    assert!(matches!(f.observe(), liveness::Observation::Interrupted(_)));
}

#[test]
fn stale_missing_future_or_failed_provider_observations_are_not_active() {
    let mut f = Fixture::new();
    for (field, value) in [
        ("observed_at", json!("2026-12-03T21:01:40Z")),
        ("observed_at", json!("2026-12-03T21:02:02Z")),
        ("observed_at", Value::Null),
        ("state", json!("failed")),
        ("state", json!("timed_out")),
        ("process_identity", Value::Null),
    ] {
        let old = f.agent[field].clone();
        f.agent[field] = value;
        assert!(
            matches!(f.observe(), liveness::Observation::Waiting(_)),
            "{field}"
        );
        f.agent[field] = old;
    }
    f.provider.stop();
    assert!(matches!(f.observe(), liveness::Observation::Interrupted(_)));
}

#[test]
fn native_validation_needs_the_current_claimant_not_a_live_provider() {
    let mut f = Fixture::new();
    f.provider.stop();
    f.activity.phase = "validating".into();
    assert_eq!(f.observe(), liveness::Observation::Active);
    f.job.status = "applying".into();
    assert_eq!(f.observe(), liveness::Observation::Active);
    f.instance.generation = uuid::Uuid::new_v4();
    assert!(matches!(f.observe(), liveness::Observation::Interrupted(_)));
}

#[test]
fn legacy_missing_owner_receipt_never_inherits_a_new_monitors_liveness() {
    let mut f = Fixture::new();
    f.activity.supervisor = None;
    assert!(matches!(f.observe(), liveness::Observation::Waiting(_)));
}
