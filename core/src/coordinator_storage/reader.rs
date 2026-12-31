//! Non-initializing reads of the project's authoritative coordinator registry.
use super::*;
use crate::{config::CoordinatorConfig, coordinator::types::CoordinatorEnvConfig};

// Keep the command's resolved storage across nested engine calls, including
// legacy entry points without an options argument. Never share it across
// projects or set process-wide defaults for other clients.
tokio::task_local! {
    static COMMAND_STORAGE: CoordinatorReader;
}

#[derive(Clone)]
pub struct CoordinatorReader {
    pub(super) root: PathBuf,
    pub(crate) sqlite: SqliteStorage,
    pub(crate) mode: CoordinatorStorageMode,
    pub max_review_cycles: Option<usize>,
    fallback: bool,
}

impl CoordinatorReader {
    pub(crate) fn current(root: &Path) -> Option<Self> {
        COMMAND_STORAGE
            .try_with(|reader| (reader.root == root).then(|| reader.clone()))
            .ok()
            .flatten()
    }

    /// Run a synchronous command using this project's resolved storage.
    /// Nested calls on the same thread reuse the selection until the command exits.
    pub fn with_command<T>(
        paths: &ProjectPaths,
        cfg: Option<&CoordinatorConfig>,
        env: &CoordinatorEnvConfig,
        run: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        if Self::current(&paths.root).is_some() {
            return run();
        }
        let reader = Self::configured(paths, cfg, env)?;
        COMMAND_STORAGE.sync_scope(reader, run)
    }

    pub fn mode(&self) -> CoordinatorStorageMode {
        self.mode
    }

    pub fn registry_path(&self) -> &Path {
        if self.mode == CoordinatorStorageMode::Json {
            &self.paths().registry_json_path
        } else {
            &self.paths().sqlite_path
        }
    }

    pub(crate) fn paths(&self) -> &CoordinatorStoragePaths {
        &self.sqlite.paths
    }

    pub fn for_project(paths: &ProjectPaths) -> Result<Self> {
        Self::configured(paths, None, &CoordinatorEnvConfig::default())
    }

    pub fn configured(
        paths: &ProjectPaths,
        cfg: Option<&CoordinatorConfig>,
        env: &CoordinatorEnvConfig,
    ) -> Result<Self> {
        if let Some(reader) = Self::current(&paths.root) {
            return Ok(reader);
        }
        let saved = if cfg.is_none()
            && paths
                .config_path
                .try_exists()
                .map_err(|e| MaccError::Validation(e.to_string()))?
        {
            crate::load_canonical_config(&paths.config_path)?
                .automation
                .coordinator
        } else {
            None
        };
        let cfg = cfg.or(saved.as_ref());
        let mut storage = CoordinatorStoragePaths::from_project_paths(paths);
        if let Some(file) = cfg.and_then(|c| c.task_registry_file.as_ref()) {
            storage.registry_json_path = paths.root.join(file);
        }
        Ok(Self {
            root: paths.root.clone(),
            max_review_cycles: env
                .max_review_cycles
                .or_else(|| cfg.and_then(|c| c.max_review_cycles)),
            sqlite: SqliteStorage::read_only(storage),
            mode: crate::coordinator::engine::resolve_storage_mode(env, cfg)?,
            fallback: env
                .legacy_json_fallback
                .or_else(|| cfg.and_then(|c| c.legacy_json_fallback))
                .unwrap_or(false),
        })
    }

    pub(crate) fn uses_sqlite(&self) -> bool {
        self.mode != CoordinatorStorageMode::Json && self.sqlite.paths.sqlite_path.exists()
    }

    fn read<T>(
        &self,
        sqlite: impl FnOnce(&SqliteStorage) -> Result<T>,
        json: impl FnOnce(&CoordinatorStoragePaths) -> Result<T>,
        empty: impl FnOnce() -> T,
    ) -> Result<T> {
        if self.uses_sqlite() {
            match sqlite(&self.sqlite) {
                Err(_) if self.fallback => (),
                result => return result,
            }
        } else if self.mode != CoordinatorStorageMode::Json && !self.fallback {
            return Ok(empty());
        }
        json(&self.sqlite.paths)
    }

    /// Edit existing tasks under the authoritative writer lock. The transaction
    /// updates changed rows only, preserving concurrent inserts, events and cursors.
    pub(crate) fn edit_tasks<T>(
        &self,
        edit: impl FnOnce(&mut TaskRegistry) -> Result<T>,
    ) -> Result<T> {
        edit_registry_at(self.sqlite.paths.clone(), self.mode, edit)
    }

    pub(crate) fn saved_registry(&self) -> Result<TaskRegistry> {
        self.read(
            SqliteStorage::load_registry,
            |paths| {
                read_registry_or_default(
                    &paths.registry_json_path,
                    "read coordinator registry json",
                )
            },
            default_registry,
        )
    }

    pub fn registry(&self) -> Result<TaskRegistry> {
        let mut registry = self.saved_registry()?;
        // A JSON registry can still serve its saved timestamps when its
        // optional SQLite telemetry is unavailable, including in fallback mode.
        if let Err(error) = self.sqlite.overlay_worker_heartbeats(&mut registry) {
            if self.mode != CoordinatorStorageMode::Json && !self.fallback {
                return Err(error);
            }
        }
        Ok(registry)
    }

    /// Includes the previous attempt's phase result for legacy checkpoint preflight failures.
    pub fn performer_result(
        &self,
        task: &crate::coordinator::model::Task,
    ) -> Result<Option<String>> {
        retained_performer_result(self.uses_sqlite().then_some(&self.sqlite), task)
    }

    pub fn snapshot(&self) -> Result<CoordinatorSnapshot> {
        self.read(
            |s| s.load_snapshot(),
            |paths| JsonStorage::new(paths.clone()).load_snapshot(),
            CoordinatorSnapshot::empty,
        )
    }

    pub fn recent_events(&self, limit: usize) -> Result<Vec<CoordinatorEventRecord>> {
        self.read(
            |s| s.load_recent_events(limit),
            |paths| {
                let mut events = JsonStorage::new(paths.clone()).load_snapshot()?.events;
                Ok(events.split_off(events.len().saturating_sub(limit)))
            },
            Vec::new,
        )
    }
}

// Earlier preflights replaced the performer's explanation. Restore it only from
// the last dev phase result before this claim in the same run and epoch.
pub(crate) fn retained_performer_result(
    storage: Option<&SqliteStorage>,
    task: &Task,
) -> Result<Option<String>> {
    const LEGACY: &str =
        "Checkpoint recovery is required before a provider invocation; existing work was preserved";
    let rt = &task.task_runtime;
    if rt.result_explanation.as_deref() != Some(LEGACY) {
        return Ok(rt.result_explanation.clone());
    }
    let (Some(storage), Some(run), Some(epoch), Some(start)) = (
        storage,
        &rt.run_id,
        rt.coordinator_epoch,
        rt.started_at
            .as_ref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()),
    ) else {
        return Ok(None);
    };
    let mut latest = None;
    storage.scan_events_newest_first(
        EventQuery {
            task_id: Some(&task.id),
            event_type: Some("phase_result"),
            skip_heartbeats: false,
        },
        |event| {
            if event.run_id.as_ref() == Some(run)
                && event.coordinator_epoch == Some(epoch)
                && event.phase.as_deref() == Some("dev")
                && event.claim_id.is_some()
                && event.claim_id != rt.claim_id
            {
                if let Ok(ts) = chrono::DateTime::parse_from_rfc3339(&event.ts) {
                    if ts < start && latest.as_ref().is_none_or(|(t, _)| ts > *t) {
                        let explanation = event
                            .payload_result_kind()
                            .filter(|kind| Some(kind.as_str()) == rt.completion_kind.as_deref())
                            .and_then(|_| event.payload_result_exp());
                        latest = Some((ts, explanation));
                    }
                }
            }
            std::ops::ControlFlow::Continue(())
        },
    )?;
    Ok(latest.and_then(|(_, exp)| exp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_storage_is_project_local_and_restored_on_error() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(temp.path());
        let other = ProjectPaths::from_root(temp.path().join("other"));
        let env = CoordinatorEnvConfig {
            storage_mode: Some("json".into()),
            ..Default::default()
        };
        let result: Result<()> = CoordinatorReader::with_command(&paths, None, &env, || {
            assert_eq!(
                CoordinatorReader::for_project(&paths)?.mode,
                CoordinatorStorageMode::Json
            );
            assert_eq!(
                CoordinatorReader::for_project(&other)?.mode,
                CoordinatorStorageMode::Sqlite
            );
            Err(MaccError::Validation("command failed".into()))
        });
        assert!(result.is_err());
        assert_eq!(
            CoordinatorReader::for_project(&paths).unwrap().mode,
            CoordinatorStorageMode::Sqlite
        );
    }

    #[test]
    fn json_registry_remains_readable_when_heartbeat_storage_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(dir.path());
        let storage = CoordinatorStoragePaths::from_project_paths(&paths);
        fs::create_dir_all(storage.sqlite_path.parent().unwrap()).unwrap();
        fs::write(&storage.sqlite_path, b"not a database").unwrap();
        fs::create_dir_all(storage.registry_json_path.parent().unwrap()).unwrap();
        fs::write(&storage.registry_json_path, r#"{"tasks":[{"id":"A"}]}"#).unwrap();
        for mode in ["json", "sqlite"] {
            let env = CoordinatorEnvConfig {
                storage_mode: Some(mode.into()),
                legacy_json_fallback: Some(true),
                ..Default::default()
            };
            let reader = CoordinatorReader::configured(&paths, None, &env).unwrap();
            assert_eq!(reader.registry().unwrap().tasks[0].id, "A");
        }
    }

    #[test]
    fn sqlite_poll_does_not_create_or_migrate_storage() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(dir.path());
        let reader = CoordinatorReader::for_project(&paths).unwrap();
        let db = &reader.sqlite.paths.sqlite_path;
        assert!(reader.registry().unwrap().tasks.is_empty());
        assert!(!db.exists());

        // An existing database without coordinator tables belongs to the writer
        // to initialize. Even if a read fails it must not change the schema.
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        let conn = Connection::open(db).unwrap();
        conn.execute_batch("CREATE TABLE sentinel (id INTEGER)")
            .unwrap();
        assert!(reader.registry().is_err());
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1);
        assert!(reader
            .sqlite
            .open()
            .unwrap()
            .execute_batch("CREATE TABLE forbidden (id INTEGER)")
            .is_err());
    }
}
