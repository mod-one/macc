//! Operator stop must cancel attached monitoring, including in-flight AI execution.
use macc_core::{
    coordinator_storage::{CoordinatorStoragePaths, SqliteStorage},
    MaccError, ProjectPaths, Result,
};
use std::time::Duration;

/// Only an explicit retry can supersede an existing stop. Keep the exception
/// local to this supervisor process and the exact failed coordinator epoch.
#[derive(Default)]
pub(crate) struct StopPolicy {
    superseded: Option<Stop>,
}

#[derive(PartialEq, Eq)]
struct Stop {
    run_id: String,
    epoch: i64,
    mode: String,
    requested_at: chrono::DateTime<chrono::FixedOffset>,
}

enum StopState {
    Clear,
    Stopped,
    FailedRun(Stop),
}

fn stop_state(paths: &ProjectPaths) -> Result<StopState> {
    let storage = CoordinatorStoragePaths::from_project_paths(paths);
    if !storage.sqlite_path.exists() {
        return Ok(StopState::Clear);
    }
    let db = SqliteStorage::new(storage);
    let run = db.get_latest_coordinator_run()?;
    if let Some(control) = db
        .get_coordinator_control()?
        .filter(|c| matches!(c.mode.as_str(), "force_stopping" | "graceful_stopping"))
    {
        let requested_at = control
            .requested_at
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
        let started_at = run
            .as_ref()
            .and_then(|r| chrono::DateTime::parse_from_rfc3339(&r.started_at).ok());
        let (Some(requested_at), Some(started_at), Some(current)) =
            (requested_at, started_at, &run)
        else {
            // Without an ordering or run identity a retry cannot supersede a stop.
            return Ok(StopState::Stopped);
        };
        if requested_at >= started_at {
            if matches!(current.status.as_str(), "blocked" | "failed" | "crashed") {
                return Ok(StopState::FailedRun(Stop {
                    run_id: current.run_id.clone(),
                    epoch: current.epoch,
                    mode: control.mode,
                    requested_at,
                }));
            }
            return Ok(StopState::Stopped);
        }
    }
    if let Some(run) = run.filter(|r| matches!(r.status.as_str(), "stopped" | "stopped_by_user")) {
        let stall_run = std::fs::read_to_string(paths.root.join(".macc/log/supervisor/stall.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|value| value["run_id"].as_str().map(str::to_owned));
        if stall_run.as_ref() != Some(&run.run_id) {
            return Ok(StopState::Stopped);
        }
    }
    Ok(StopState::Clear)
}

impl StopPolicy {
    pub(crate) fn request_retry(
        paths: &ProjectPaths,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<Self> {
        let superseded = match stop_state(paths)? {
            StopState::FailedRun(stop) if stop.requested_at < at => Some(stop),
            _ => None,
        };
        super::report::write_json(
            &paths.root.join(".macc/state/supervisor-retry-request.json"),
            &serde_json::json!({"requested_at": at.to_rfc3339()}),
        )?;
        Ok(Self { superseded })
    }

    pub(super) fn record_retry(&self, trigger: &mut serde_json::Value) {
        trigger["reason"] = serde_json::json!("explicit_retry");
        if let Some(stop) = &self.superseded {
            trigger["superseded_stop"] = serde_json::json!({
                "run_id": stop.run_id,
                "epoch": stop.epoch,
                "mode": stop.mode,
                "requested_at": stop.requested_at.to_rfc3339(),
            });
        }
    }

    pub(super) fn ensure_not_stopped(&self, paths: &ProjectPaths) -> Result<()> {
        if self.requested(paths)? {
            return Err(MaccError::Validation(
                "Operator stopped coordinator; intervention canceled without restart".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn requested(&self, paths: &ProjectPaths) -> Result<bool> {
        Ok(match stop_state(paths)? {
            StopState::Clear => false,
            StopState::Stopped => true,
            StopState::FailedRun(stop) => self.superseded.as_ref() != Some(&stop),
        })
    }
}

pub(super) async fn wait_for_operator_stop(
    policy: &StopPolicy,
    paths: &ProjectPaths,
    attached: bool,
    instance: &macc_core::supervisor::instance::Instance,
) -> Result<()> {
    loop {
        // A storage problem does not authorize shutdown; normal monitoring reports it.
        if instance.stop_requested() || (attached && policy.requested(paths).unwrap_or(false)) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use macc_core::coordinator_storage::{CoordinatorControl, CoordinatorRun};

    fn fixture() -> (
        tempfile::TempDir,
        ProjectPaths,
        SqliteStorage,
        CoordinatorRun,
        CoordinatorControl,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(temp.path());
        let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let run = CoordinatorRun {
            run_id: "run".into(),
            pid: 9999999,
            hostname: "test".into(),
            started_at: "2026-10-04T10:00:00Z".into(),
            last_tick_at: None,
            stopped_at: None,
            status: "crashed".into(),
            epoch: 1,
            version: "test".into(),
            stop_reason: None,
        };
        let control = CoordinatorControl {
            mode: "force_stopping".into(),
            requested_at: Some("2026-10-04T09:00:00Z".into()),
            requested_by: Some("tui".into()),
            drain_snapshot_json: None,
            force_grace_seconds: None,
            cleanup_after_force: None,
            reason: Some("operator stop".into()),
        };
        (temp, paths, db, run, control)
    }

    #[test]
    fn retry_supersedes_only_the_observed_stop_for_this_failed_epoch() {
        let (_temp, paths, db, mut run, mut control) = fixture();
        db.upsert_coordinator_run(&run).unwrap();
        control.requested_at = Some("2026-10-04T11:00:00Z".into());
        db.set_coordinator_control(&control).unwrap();
        let at = "2026-10-04T12:00:00Z".parse().unwrap();
        let retry = StopPolicy::request_retry(&paths, at).unwrap();
        retry.ensure_not_stopped(&paths).unwrap();
        assert!(
            StopPolicy::default().requested(&paths).unwrap(),
            "the retry ticket alone grants no override"
        );
        assert_eq!(
            db.get_coordinator_control().unwrap().unwrap().requested_at,
            control.requested_at
        );
        run.epoch += 1;
        db.upsert_coordinator_run(&run).unwrap();
        assert!(retry.requested(&paths).unwrap());
        run.epoch -= 1;
        db.upsert_coordinator_run(&run).unwrap();
        for time in ["2026-10-04T12:00:00Z", "2026-10-04T12:00:01Z"] {
            control.requested_at = Some(time.into());
            db.set_coordinator_control(&control).unwrap();
            assert!(retry.ensure_not_stopped(&paths).is_err());
            // A stop issued during daemon startup also wins.
            assert!(StopPolicy::request_retry(&paths, at)
                .unwrap()
                .requested(&paths)
                .unwrap());
        }
    }

    #[test]
    fn retry_cannot_override_a_live_or_intentionally_stopped_run() {
        let (_temp, paths, db, mut run, mut control) = fixture();
        control.requested_at = Some("2026-10-04T10:01:00Z".into());
        db.set_coordinator_control(&control).unwrap();
        for status in ["running", "draining", "stopped", "stopped_by_user"] {
            run.status = status.into();
            db.upsert_coordinator_run(&run).unwrap();
            let retry =
                StopPolicy::request_retry(&paths, "2026-10-04T11:00:00Z".parse().unwrap()).unwrap();
            assert!(retry.requested(&paths).unwrap(), "{status}");
        }
    }

    #[test]
    fn explicit_force_stop_is_detected_but_old_requests_and_crashes_are_not() {
        let (_temp, paths, db, mut run, mut control) = fixture();
        db.upsert_coordinator_run(&run).unwrap();
        assert!(!StopPolicy::default().requested(&paths).unwrap());
        db.set_coordinator_control(&control).unwrap();
        assert!(!StopPolicy::default().requested(&paths).unwrap());
        control.requested_at = Some("2026-10-04T11:00:00Z".into());
        db.set_coordinator_control(&control).unwrap();
        assert!(StopPolicy::default().requested(&paths).unwrap());
        run.status = "stopped_by_user".into();
        db.upsert_coordinator_run(&run).unwrap();
        assert!(StopPolicy::default().requested(&paths).unwrap());
        control.requested_at = Some("2026-10-04T09:00:00Z".into());
        db.set_coordinator_control(&control).unwrap();
        std::fs::create_dir_all(paths.root.join(".macc/log/supervisor")).unwrap();
        std::fs::write(
            paths.root.join(".macc/log/supervisor/stall.json"),
            r#"{"run_id":"run"}"#,
        )
        .unwrap();
        assert!(
            !StopPolicy::default().requested(&paths).unwrap(),
            "supervisor stall recovery must keep monitoring"
        );
    }
}
