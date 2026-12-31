//! Process observations are replaceable telemetry, independent of event replay.
use super::*;

/// Add process observations to a live view. Keep telemetry out of canonical
/// snapshot comparisons used to fence retries and operator decisions.
pub fn refresh_worker_heartbeats(paths: &ProjectPaths, registry: &mut TaskRegistry) -> Result<()> {
    SqliteStorage::read_only(CoordinatorStoragePaths::from_project_paths(paths))
        .overlay_worker_heartbeats(registry)
}

impl SqliteStorage {
    pub(crate) fn record_worker_heartbeat(
        &self,
        task: &str,
        claim: &str,
        run: &str,
        phase: &str,
        attempt: &str,
        observed: chrono::DateTime<Utc>,
    ) -> Result<()> {
        let conn = self.open()?;
        self.init_schema(&conn)?;
        conn.execute(
            "INSERT INTO worker_heartbeats(task_id,claim_id,run_id,phase,attempt,started_ms,observed_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?6)
             ON CONFLICT(task_id,claim_id,run_id,phase,attempt) DO UPDATE
             SET started_ms=min(started_ms,excluded.started_ms), observed_ms=max(observed_ms,excluded.observed_ms)",
            params![
                task,
                claim,
                run,
                phase,
                attempt,
                observed.timestamp_millis()
            ],
        )
        .map_err(sql_err)?;
        Ok(())
    }

    /// JSON registries use the same local telemetry as the IPC listener.
    pub(crate) fn overlay_worker_heartbeats(&self, registry: &mut TaskRegistry) -> Result<()> {
        for task in &mut registry.tasks {
            task.task_runtime.discard_previous_pulse();
        }
        if self.paths.sqlite_path.is_file() {
            let conn = self.open()?;
            Self::read_worker_heartbeats(&conn, registry)?;
        }
        Ok(())
    }

    fn read_worker_heartbeats(conn: &Connection, registry: &mut TaskRegistry) -> Result<()> {
        if !conn
            .query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='worker_heartbeats')", [], |row| row.get::<_, bool>(0))
            .map_err(sql_err)?
        {
            return Ok(()); // A read-only client can open a pre-migration database.
        }
        let mut query = conn
            .prepare_cached(
                "SELECT attempt, started_ms, observed_ms FROM worker_heartbeats
                 WHERE task_id=?1 AND claim_id=?2 AND run_id=?3 AND phase=?4",
            )
            .map_err(sql_err)?;
        for task in &mut registry.tasks {
            let rt = &task.task_runtime;
            let mut rows = query
                .query(params![
                    task.id,
                    rt.claim_id.as_deref().unwrap_or_default(),
                    rt.run_id.as_deref().unwrap_or_default(),
                    task.current_phase()
                ])
                .map_err(sql_err)?;
            let mut latest = None;
            while let Some(row) = rows.next().map_err(sql_err)? {
                let key: String = row.get(0).map_err(sql_err)?;
                let started: i64 = row.get(1).map_err(sql_err)?;
                let observed: i64 = row.get(2).map_err(sql_err)?;
                if let Some(rank) = rt.heartbeat_rank(&key, started) {
                    latest = latest.max(Some((rank, observed)));
                }
            }
            if let Some(time) =
                latest.and_then(|(_, ms)| chrono::DateTime::from_timestamp_millis(ms))
            {
                task.task_runtime.observe_heartbeat(time);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previous_phase_and_late_fix_attempts_cannot_replace_the_current_pulse() {
        let root = tempfile::tempdir().unwrap();
        let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(
            &ProjectPaths::from_root(root.path()),
        ));
        let pulse = |phase: &str, attempt: &str, seconds| {
            db.record_worker_heartbeat(
                "A",
                "claim",
                "run",
                phase,
                attempt,
                chrono::DateTime::from_timestamp(seconds, 0).unwrap(),
            )
            .unwrap();
        };
        let mut registry = TaskRegistry::from_value(&json!({"tasks":[{"id":"A","task_runtime":{
            "claim_id":"claim","run_id":"run","current_phase":"fix",
            "phase_started_at":"1970-01-01T00:15:00Z","last_heartbeat":"1970-01-01T00:15:01Z"
        }}]}))
        .unwrap();
        let check = |registry: &mut TaskRegistry, seconds| {
            db.overlay_worker_heartbeats(registry).unwrap();
            let last = registry.tasks[0]
                .task_runtime
                .last_heartbeat
                .as_deref()
                .unwrap();
            assert_eq!(
                last.parse::<chrono::DateTime<Utc>>().unwrap().timestamp(),
                seconds
            );
        };
        pulse("dev", "1", 1);
        check(&mut registry, 901);
        pulse("dev", "1", 980);
        pulse("fix", "old", 899);
        pulse("fix", "old", 970);
        check(&mut registry, 901);
        registry.tasks[0].task_runtime.attempt = Some(2);
        pulse("fix", "1", 960);
        pulse("fix", "2", 900);
        check(&mut registry, 901);
        pulse("fix", "2", 903);
        pulse("fix", "1", 990);
        check(&mut registry, 903);
        let rt = &mut registry.tasks[0].task_runtime;
        rt.start_phase("fix", "1970-01-01T00:16:40Z");
        let first = rt.heartbeat_source.clone().unwrap();
        pulse("fix", &format!("{first}:1"), 1001);
        check(&mut registry, 1001);
        // Two launches can share the same second, claim and task attempt.
        let rt = &mut registry.tasks[0].task_runtime;
        rt.start_phase("fix", "1970-01-01T00:16:40Z");
        let second = rt.heartbeat_source.clone().unwrap();
        pulse("fix", &format!("{first}:1"), 1008);
        db.overlay_worker_heartbeats(&mut registry).unwrap();
        assert_eq!(registry.tasks[0].task_runtime.last_heartbeat, None);
        pulse("fix", &format!("{second}:1"), 1002);
        pulse("fix", &format!("{second}:2"), 1003);
        pulse("fix", &format!("{second}:1"), 1009);
        check(&mut registry, 1003);
    }

    #[test]
    fn stale_policy_waits_for_the_current_phase_and_ignores_old_dev_pulses() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(root.path());
        let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let now = Utc::now();
        let old = now - chrono::Duration::seconds(900);
        let cfg = crate::coordinator::types::CoordinatorEnvConfig {
            stale_in_progress_seconds: Some(60),
            stale_action: Some("block".into()),
            ..Default::default()
        };
        let apply = || {
            crate::coordinator::control_plane::apply_stale_heartbeat_policy(
                root.path(),
                &cfg,
                None,
                None,
            )
            .unwrap()
        };
        for (start, pulse, expected) in [
            (now, Some(now), 0),
            (now, None, 0),
            (now, Some(old), 0),
            (old, Some(old), 1),
        ] {
            let registry = json!({"tasks":[{"id":"A","state":"in_progress","task_runtime":{
                "status":"running","claim_id":"claim","run_id":"run","current_phase":"fix",
                "phase_started_at":start.to_rfc3339(),"started_at":old.to_rfc3339(),"last_heartbeat":pulse.map(|t| t.to_rfc3339())
            }}]});
            crate::coordinator::state::coordinator_state_registry_save(
                root.path(),
                &BTreeMap::new(),
                &registry,
            )
            .unwrap();
            db.record_worker_heartbeat("A", "claim", "run", "dev", "1", old)
                .unwrap();
            assert_eq!(apply(), expected);
        }
    }

    #[test]
    fn only_latest_pulse_per_attempt_is_kept_and_old_workers_cannot_refresh_live_rows() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(root.path());
        let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let pulse = |claim, phase, attempt, seconds| {
            db.record_worker_heartbeat(
                "A",
                claim,
                "run",
                phase,
                attempt,
                chrono::DateTime::from_timestamp(seconds, 0).unwrap(),
            )
            .unwrap();
        };
        pulse("current", "dev", "1", 10);
        pulse("current", "fix", "2", 16);
        pulse("current", "fix", "2", 20);
        pulse("current", "fix", "2", 18); // duplicate arriving late
        pulse("current", "dev", "1", 22); // superseded process
        pulse("retired", "dev", "1", 25);
        let mut registry = TaskRegistry::from_value(&json!({"tasks":[{"id":"A","task_runtime":{
            "claim_id":"current","run_id":"run","current_phase":"fix",
            "first_started_at":"1970-01-01T00:00:01Z","started_at":"1970-01-01T00:00:10Z",
            "phase_started_at":"1970-01-01T00:00:15Z"}}]}))
        .unwrap();
        db.overlay_worker_heartbeats(&mut registry).unwrap();
        let row = crate::coordinator::view_model::LiveTaskRow::from_task(
            &registry.tasks[0],
            chrono::DateTime::from_timestamp(21, 0).unwrap(),
            String::new(),
        );
        assert_eq!(row.age.as_secs(), 20);
        assert_eq!(row.phase_age.unwrap().as_secs(), 6);
        assert_eq!(row.heartbeat_age.unwrap().as_secs(), 1);
        let counts: (i64, i64) = db
            .open()
            .unwrap()
            .query_row(
                "SELECT (SELECT count(*) FROM worker_heartbeats), (SELECT count(*) FROM events)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts, (3, 0));
    }
}
