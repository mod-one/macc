//! Process observations are replaceable telemetry, independent of event replay.
use super::*;
use rusqlite::OptionalExtension;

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
        if self.paths.sqlite_path.is_file() {
            let conn = self.open()?;
            Self::read_worker_heartbeats(&conn, registry)?;
        }
        Ok(())
    }

    pub(super) fn read_worker_heartbeats(
        conn: &Connection,
        registry: &mut TaskRegistry,
    ) -> Result<()> {
        if !conn
            .query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='worker_heartbeats')", [], |row| row.get::<_, bool>(0))
            .map_err(sql_err)?
        {
            return Ok(()); // A read-only client can open a pre-migration database.
        }
        let mut query = conn
            .prepare_cached(
                "SELECT observed_ms FROM worker_heartbeats
             WHERE task_id=?1 AND claim_id=?2 AND run_id=?3 ORDER BY started_ms DESC, rowid DESC LIMIT 1",
            )
            .map_err(sql_err)?;
        for task in &mut registry.tasks {
            let rt = &mut task.task_runtime;
            let ms: Option<i64> = query
                .query_row(
                    params![
                        task.id,
                        rt.claim_id.as_deref().unwrap_or_default(),
                        rt.run_id.as_deref().unwrap_or_default()
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql_err)?;
            if let Some(time) = ms.and_then(chrono::DateTime::from_timestamp_millis) {
                rt.last_heartbeat = Some(time.to_rfc3339());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
