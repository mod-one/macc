//! Report queue-level failures without changing the outcome of an individual PRD.
use super::*;
use crate::config::CoordinatorConfig;

pub fn is_transition_error(message: &str) -> bool {
    message.contains(transition::CODE)
        || (message.contains("Cannot replace registry with ")
            && message.contains(": unfinished work outside this PRD:"))
}

impl Progress {
    pub fn matches_config(&self, config: &CoordinatorConfig) -> bool {
        !self.entries.is_empty()
            && self
                .entries
                .iter()
                .map(|e| &e.path)
                .eq(config.prd_files.iter())
    }

    pub fn transition_stop(&self) -> Option<&str> {
        self.reason.as_deref().filter(|reason| {
            self.status == "blocked"
                && self.next < self.entries.len()
                && is_transition_error(reason)
        })
    }

    /// Queue health is about the series; a successful entry must not clear
    /// the supervisor's ledger while the next entry is waiting or blocked.
    pub fn idle_health(&self) -> &'static str {
        match self.status.as_str() {
            "completed" if self.next == self.entries.len() && self.continuity.is_empty() => {
                "completed"
            }
            "blocked" | "failed" => "blocked",
            _ => "waiting",
        }
    }
}

pub(crate) fn stop_after_entry(
    paths: &crate::ProjectPaths,
    sqlite: &crate::coordinator_storage::SqliteStorage,
    run_id: &str,
) -> Result<Option<String>> {
    if !run_id.starts_with("queue-") {
        return Ok(None);
    }
    let progress = load(&paths.root)?;
    let Some(reason) = progress.transition_stop() else {
        return Ok(None);
    };
    let Some(previous) = progress.next.checked_sub(1) else {
        return Ok(None);
    };
    let expected = format!(
        "PRD {}/{}: {}",
        previous + 1,
        progress.entries.len(),
        progress.entries[previous].path
    );
    let mut matched = false;
    sqlite.scan_events_newest_first(
        crate::coordinator_storage::EventQuery {
            event_type: Some("prd_queue_completed_entry"),
            ..Default::default()
        },
        |e| {
            matched = e.run_id.as_deref() == Some(run_id) && e.message() == Some(expected.as_str());
            std::ops::ControlFlow::Break(())
        },
    )?;
    Ok(matched.then(|| reason.to_owned()))
}

/// Older coordinators persisted the queue reason but emitted no failure event
/// for a registry switch. Only attribute that reason to a matching managed run.
pub(crate) fn managed_handoff_failure(
    paths: &crate::ProjectPaths,
    started_at: &str,
) -> Result<Option<String>> {
    use crate::coordinator_storage::{CoordinatorStoragePaths, SqliteStorage};
    let storage = CoordinatorStoragePaths::from_project_paths(paths);
    if !storage.sqlite_path.is_file() {
        return Ok(None);
    }
    let db = SqliteStorage::new(storage);
    let Some(run) = db.get_latest_coordinator_run()? else {
        return Ok(None);
    };
    if run.status != "success"
        || !run
            .stopped_at
            .as_deref()
            .and_then(|end| chrono::DateTime::parse_from_rfc3339(end).ok())
            .zip(chrono::DateTime::parse_from_rfc3339(started_at).ok())
            .is_some_and(|(end, start)| end >= start)
    {
        return Ok(None);
    }
    stop_after_entry(paths, &db, &run.run_id)
}
