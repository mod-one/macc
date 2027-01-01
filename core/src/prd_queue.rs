//! Ordered PRD inputs shared by the coordinator and its terminal clients.
mod budget;
mod continuity;
mod delivery;
pub use continuity::Continuity;
pub use continuity::{answer_plan, decision_plan, revocation_plan};
pub(crate) use continuity::{displays_plan, retained_tasks, sync_dependencies};
mod identity;
mod logging;
mod manual_delivery;
pub mod plan_registry;
mod probes;
mod progress_store;
pub use probes::has_parked_checks;
pub(crate) use probes::replay_parked;
pub mod reporting;
mod reporting_phase;
pub use plan_registry::registry_for_plan;
pub mod readiness;
pub mod recovery;
mod resume_checkpoint;
pub mod review;
pub mod transition;
mod transition_safety;
#[cfg(test)]
mod transition_tests;
use crate::coordinator::EventKind;
use crate::{MaccError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

fn invalid(message: impl Into<String>) -> MaccError {
    MaccError::Validation(message.into())
}

pub fn read(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|source| MaccError::Io {
        path: path.display().to_string(),
        action: "read PRD queue input".into(),
        source,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub fingerprint: String,
    pub task_ids: Vec<String>,
}

/// Result of a best-effort import. Rejections never delete or edit source files.
#[derive(Debug, Default)]
pub struct ImportReport {
    pub files: Vec<String>,
    pub added: usize,
    pub skipped: usize,
    pub warnings: Vec<String>,
}

impl ImportReport {
    pub fn message(&self) -> String {
        let mut message = format!(
            "Added {} PRD(s); skipped {} file(s).",
            self.added, self.skipped
        );
        if !self.warnings.is_empty() {
            message
                .push_str("\nWarning: rejected files were not added; source files are unchanged.");
            for warning in &self.warnings {
                message.push_str(&format!("\n- {warning}"));
            }
        }
        message
    }
}

/// Import immediate JSON children in name order, retaining valid files and
/// reporting each rejected candidate instead of aborting the whole folder.
pub fn import(root: &Path, input: &str, current: &[String]) -> Result<ImportReport> {
    if input.trim().is_empty() {
        return Err(invalid("Enter a PRD file or directory path."));
    }
    let path = root.join(input);
    let candidates = if path.is_dir() {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&path).map_err(|e| invalid(e.to_string()))? {
            let entry = entry.map_err(|e| invalid(e.to_string()))?;
            let kind = entry.file_type().map_err(|e| invalid(e.to_string()))?;
            if entry.path().extension().is_some_and(|ext| ext == "json")
                && (kind.is_file() || kind.is_symlink())
            {
                files.push(entry.path());
            }
        }
        files.sort();
        files
    } else {
        vec![path]
    };
    if candidates.is_empty() {
        return Err(invalid("No JSON files found in this directory."));
    }
    // Existing invalid entries must be repaired explicitly, not silently removed.
    let mut inspected = current
        .iter()
        .map(|file| {
            let (mut entry, deps) = inspect(&root.join(file))?;
            entry.path = file.clone();
            Ok((entry, deps))
        })
        .collect::<Result<Vec<_>>>()?;
    validate_inspected(&inspected)?;
    let canonical_root = root.canonicalize().map_err(|e| invalid(e.to_string()))?;
    let mut report = ImportReport {
        files: current.to_vec(),
        ..Default::default()
    };
    let mut seen: HashSet<PathBuf> = current
        .iter()
        .map(|p| root.join(p).canonicalize())
        .collect::<std::io::Result<_>>()
        .map_err(|e| invalid(e.to_string()))?;
    for candidate in candidates {
        let attempt = (|| -> Result<Option<String>> {
            let path = candidate
                .canonicalize()
                .map_err(|e| invalid(e.to_string()))?;
            if seen.contains(&path) {
                return Ok(None);
            }
            let file = path
                .strip_prefix(&canonical_root)
                .unwrap_or(&path)
                .display()
                .to_string();
            if !path.is_file() {
                return Err(invalid("Not a regular PRD file"));
            }
            let (mut entry, deps) = inspect(&path)?;
            entry.path = file.clone();
            inspected.push((entry, deps));
            if let Err(error) = validate_inspected(&inspected) {
                inspected.pop();
                return Err(error);
            }
            seen.insert(path);
            Ok(Some(file))
        })();
        match attempt {
            Ok(Some(file)) => {
                report.files.push(file);
                report.added += 1;
            }
            Ok(None) => report.skipped += 1,
            Err(error) => {
                report.skipped += 1;
                report
                    .warnings
                    .push(format!("{}: {error}", candidate.display()));
            }
        }
    }
    Ok(report)
}

fn inspect(path: &Path) -> Result<(Entry, Vec<Vec<String>>)> {
    let bytes = read(path)?;
    let _: crate::coordinator::model::PrdInput =
        serde_json::from_slice(&bytes).map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    if value
        .get("requires_previous_prd_completion")
        .is_some_and(|flag| !flag.is_boolean())
    {
        return Err(invalid(format!(
            "{}: requires_previous_prd_completion must be a boolean",
            path.display()
        )));
    }
    let validation = crate::prd_generation::validation::validate_prd_content(
        std::str::from_utf8(&bytes).map_err(|e| invalid(e.to_string()))?,
        path,
    );
    if !validation.ok {
        return Err(invalid(format!(
            "{}: {}",
            path.display(),
            validation.errors.join("; ")
        )));
    }
    let tasks = value
        .get("tasks")
        .and_then(Value::as_array)
        .filter(|tasks| !tasks.is_empty())
        .ok_or_else(|| {
            invalid(format!(
                "{}: non-empty tasks array required",
                path.display()
            ))
        })?;
    let mut ids = Vec::new();
    let mut deps = Vec::new();
    for task in tasks {
        let id = task
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| invalid(format!("{}: task ID missing", path.display())))?;
        ids.push(id.to_owned());
        let dependencies = match task.get("dependencies") {
            None => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .filter(|id| !id.trim().is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| invalid(format!("{id}: dependency must be a task ID")))
                })
                .collect::<Result<_>>()?,
            Some(_) => return Err(invalid(format!("{id}: dependencies must be an array"))),
        };
        deps.push(dependencies);
    }
    let positions: std::collections::HashMap<_, _> =
        ids.iter().enumerate().map(|(i, id)| (id, i)).collect();
    let mut remaining = vec![0usize; ids.len()];
    let mut consumers = vec![Vec::new(); ids.len()];
    for (i, dependencies) in deps.iter().enumerate() {
        for dep in dependencies {
            if let Some(&parent) = positions.get(dep) {
                remaining[i] += 1;
                consumers[parent].push(i);
            }
        }
    }
    let mut ready: Vec<_> = remaining
        .iter()
        .enumerate()
        .filter_map(|(i, n)| (*n == 0).then_some(i))
        .collect();
    let mut resolved = 0;
    while let Some(i) = ready.pop() {
        resolved += 1;
        for &child in &consumers[i] {
            remaining[child] -= 1;
            if remaining[child] == 0 {
                ready.push(child);
            }
        }
    }
    if resolved != ids.len() {
        return Err(invalid(format!(
            "{}: dependency cycle involving {}",
            path.display(),
            ids.iter()
                .enumerate()
                .filter(|(i, _)| remaining[*i] > 0)
                .map(|(_, id)| id.clone())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    Ok((
        Entry {
            path: path.display().to_string(),
            fingerprint: format!("{:x}", Sha256::digest(bytes)),
            task_ids: ids,
        },
        deps,
    ))
}

pub fn validate(root: &Path, files: &[String]) -> Result<Vec<Entry>> {
    let inspected = files
        .iter()
        .map(|file| {
            let (mut entry, deps) = inspect(&root.join(file))?;
            entry.path = file.clone();
            Ok((entry, deps))
        })
        .collect::<Result<Vec<_>>>()?;
    validate_inspected(&inspected)?;
    Ok(inspected.into_iter().map(|(entry, _)| entry).collect())
}

fn validate_inspected(inspected: &[(Entry, Vec<Vec<String>>)]) -> Result<()> {
    let mut seen = HashSet::new();
    for (entry, _) in inspected {
        for id in &entry.task_ids {
            if !seen.insert(id) {
                return Err(invalid(format!("Duplicate task ID in PRD queue: {id}")));
            }
        }
    }
    let mut available = HashSet::new();
    for (entry, deps) in inspected {
        available.extend(entry.task_ids.iter());
        for dependency in deps.iter().flatten() {
            if seen.contains(dependency) && !available.contains(dependency) {
                return Err(invalid(format!(
                    "{} depends on later PRD task {dependency}; reorder the queue",
                    entry.path
                )));
            }
        }
    }
    Ok(())
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Progress {
    pub entries: Vec<Entry>,
    pub next: usize,
    pub status: String,
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Continuity::is_empty")]
    #[doc(hidden)]
    pub continuity: Continuity,
}

impl Progress {
    pub fn completed_count(&self) -> usize {
        if self.status == "completed" {
            return self.entries.len();
        }
        continuity::first_open(self) + self.continuity.delivered.len()
    }

    pub(crate) fn delivered_at(&self, index: usize) -> bool {
        index < continuity::first_open(self) || self.continuity.delivered.contains(&index)
    }

    pub fn retained_prds(&self) -> impl Iterator<Item = (&Entry, Vec<String>)> {
        self.continuity
            .parked
            .iter()
            .filter(|(index, _)| **index != self.next)
            .filter_map(|(index, registry)| {
                self.entries
                    .get(*index)
                    .map(|entry| (entry, incomplete_tasks(entry, registry)))
            })
    }
}

/// A scoped run cannot replace a live registry while the queue owes a restore.
pub(crate) fn require_active_scope(root: &Path, explicit: &str) -> Result<()> {
    let progress = load(root)?;
    if !progress.continuity.is_empty()
        && progress.entries.get(progress.next).is_none_or(|entry| {
            let target = root.join(explicit);
            root.join(&entry.path) != target
        })
    {
        return Err(invalid(
            "The queue contains retained PRDs. Resume the queue to preserve their work.",
        ));
    }
    Ok(())
}

/// Actionable "queue changed" error: names what differs and the commands to run.
pub(crate) fn changed_error(recorded: &[Entry], current: &[Entry]) -> MaccError {
    let mut details = Vec::new();
    for entry in current {
        match recorded.iter().find(|e| e.path == entry.path) {
            None => details.push(format!("added: {}", entry.path)),
            Some(old) if old.fingerprint != entry.fingerprint => {
                details.push(format!("content modified: {}", entry.path))
            }
            _ => {}
        }
    }
    for entry in recorded {
        if !current.iter().any(|e| e.path == entry.path) {
            details.push(format!("removed: {}", entry.path));
        }
    }
    if details.is_empty() {
        details.push("the PRD order changed".into());
    }
    invalid(format!(
        "MACC-PRD-QUEUE-TRANSITION: PRD queue changed since progress was last recorded ({}).\n\
         What to do:\n  \
         1. Review the queue:      macc coordinator prds check\n  \
         2. Inspect the progress:  macc coordinator prds status\n  \
         3. If the change is intended, accept it as the new baseline (the cursor returns to the first PRD; delivered tasks are kept):\n     \
         macc coordinator prds reset\n  \
         4. Then retry your command.",
        details.join("; ")
    ))
}

pub fn state_path(root: &Path) -> PathBuf {
    root.join(".macc/state/prd-queue.json")
}

pub fn active_path(
    root: &Path,
    config: Option<&crate::config::CoordinatorConfig>,
    explicit: Option<&str>,
) -> Result<PathBuf> {
    if let Some(path) = explicit {
        require_active_scope(root, path)?;
        return Ok(root.join(path));
    }
    if let Some(config) = config.filter(|c| !c.prd_files.is_empty()) {
        let entries = validate(root, &config.prd_files)?;
        let progress = transition::preview(root, config, &entries)?;
        return config
            .prd_files
            .get(progress.next)
            .map(|p| root.join(p))
            .ok_or_else(|| {
                invalid(
                    "PRD queue completed. Reset progress explicitly to start another execution.",
                )
            });
    }
    Ok(root.join(
        config
            .and_then(|c| c.prd_file.as_deref())
            .unwrap_or("prd.json"),
    ))
}

/// The PRD the coordinator is working through, for live clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CurrentPrd {
    /// Path as configured, relative to the project root.
    pub path: String,
    /// File name alone.
    pub name: String,
    /// 1-based position in the PRD queue (1 without a queue).
    pub position: usize,
    pub total: usize,
    /// Every PRD of the queue has been executed; `path` is the last one.
    pub completed: bool,
    /// Other queue entries retained while this PRD is selected (1-based).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retained_positions: Vec<usize>,
}
impl CurrentPrd {
    /// `03-web.prd.json (2/26)`; the position is omitted for a single PRD.
    pub fn label(&self) -> String {
        let current = match (self.total, self.completed) {
            (0 | 1, _) => self.name.clone(),
            (total, true) => format!("{} ({total}/{total} done)", self.name),
            (total, false) => format!("{} ({}/{total})", self.name, self.position),
        };
        if self.retained_positions.is_empty() {
            return current;
        }
        let retained = self
            .retained_positions
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        format!("{current} · Still open: PRD {retained}")
    }
}

/// Display-only counterpart of [`active_path`]: never fails on a changed or
/// completed queue, it reports what the recorded cursor points at.
pub fn current(root: &Path, config: Option<&crate::config::CoordinatorConfig>) -> CurrentPrd {
    let files = config.map(|c| c.prd_files.as_slice()).unwrap_or_default();
    let (path, position, completed, retained_positions) = if files.is_empty() {
        let single = config.and_then(|c| c.prd_file.as_deref());
        (
            single.unwrap_or("prd.json").to_owned(),
            1,
            false,
            Vec::new(),
        )
    } else {
        // Display-only: do not run Git/storage safety checks on every TUI frame.
        let (next, parked) = load(root)
            .map(|p| {
                let old: Vec<_> = p.entries.iter().map(|e| e.path.as_str()).collect();
                let proposed: Vec<_> = files.iter().map(String::as_str).collect();
                if old.is_empty() || proposed.starts_with(&old) {
                    (
                        p.next,
                        p.continuity
                            .parked
                            .keys()
                            .filter(|&&i| i != p.next)
                            .map(|i| i + 1)
                            .collect(),
                    )
                } else {
                    (0, Vec::new())
                }
            })
            .unwrap_or_default();
        let index = next.min(files.len() - 1);
        (files[index].clone(), index + 1, next >= files.len(), parked)
    };
    let name = Path::new(&path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.clone());
    CurrentPrd {
        path,
        name,
        position,
        total: files.len().max(1),
        completed,
        retained_positions,
    }
}

pub fn load(root: &Path) -> Result<Progress> {
    let path = state_path(root);
    if !path.exists() {
        return Ok(Progress::default());
    }
    serde_json::from_slice(&read(&path)?)
        .map_err(|e| invalid(format!("Invalid queue progress: {e}")))
}

pub fn save(root: &Path, progress: &Progress) -> Result<()> {
    progress_store::save_refreshed(root, &mut progress.clone())
}

fn incomplete_tasks(
    entry: &Entry,
    registry: &crate::coordinator::model::TaskRegistry,
) -> Vec<String> {
    entry
        .task_ids
        .iter()
        .filter(|id| {
            registry
                .find_task(id)
                .is_none_or(|task| !delivery::finished(task))
        })
        .cloned()
        .collect()
}

fn prepare_registry_transition(
    paths: &crate::ProjectPaths,
    storage: &dyn crate::coordinator_storage::CoordinatorStorage,
    progress: &mut Progress,
    entry: &Entry,
) -> Result<()> {
    // Preserve completed registry tasks for diagnostics before the next PRD sync replaces them.
    let mut snapshot = storage.load_snapshot()?;
    let unsafe_tasks = delivery::unfinished_outside(&snapshot.registry, entry);
    if !unsafe_tasks.is_empty() {
        progress.status = "blocked".into();
        let reason = format!("{}: Cannot replace registry with {}: unfinished work outside this PRD: {}. Inspect the owning PRD with `macc coordinator prds status` before resuming.", transition::CODE, entry.path, unsafe_tasks.join(", "));
        progress.reason = Some(reason.clone());
        save(&paths.root, progress)?;
        crate::coordinator::helpers::append_coordinator_event_with_severity(
            &paths.root,
            EventKind::PrdQueueStopped,
            "-",
            "run",
            "blocked",
            &reason,
            "blocking",
        )?;
        return Err(invalid(reason));
    }
    let archive = paths.root.join(format!(
        ".macc/state/prd-queue-registry-{}.json",
        progress.next
    ));
    crate::atomic_write(
        paths,
        &archive,
        &serde_json::to_vec_pretty(&snapshot.registry).map_err(|e| invalid(e.to_string()))?,
    )?;
    for task in &snapshot.registry.tasks {
        if task.satisfies_dependants() {
            snapshot
                .registry
                .external_merged_task_ids
                .insert(task.id.clone());
        }
    }
    storage.save_snapshot(&snapshot)
}

pub async fn run(
    root: &Path,
    canonical: &crate::config::CanonicalConfig,
    config: &crate::config::CoordinatorConfig,
    env: &crate::coordinator::types::CoordinatorEnvConfig,
    logger: Option<&dyn crate::coordinator::control_plane::CoordinatorLog>,
) -> Result<()> {
    let result = run_queue(root, canonical, config, env, logger).await;
    logging::finish(root, logger, &result);
    result
}

fn retain_on_operator_stop(root: &Path, reason: Option<&str>) -> Result<bool> {
    let mut progress = load(root)?;
    let reason = reason.unwrap_or("Coordinator stopped by operator.");
    progress.status = "stopped_by_user".into();
    progress.reason = Some(reason.into());
    save(root, &progress)?;
    crate::coordinator::helpers::append_coordinator_event_with_severity(
        root,
        EventKind::PrdQueueStopped,
        "-",
        "run",
        "stopped_by_user",
        reason,
        "info",
    )?;
    Ok(false)
}

async fn run_queue(
    root: &Path,
    canonical: &crate::config::CanonicalConfig,
    config: &crate::config::CoordinatorConfig,
    env: &crate::coordinator::types::CoordinatorEnvConfig,
    logger: Option<&dyn crate::coordinator::control_plane::CoordinatorLog>,
) -> Result<()> {
    use crate::coordinator_storage::{
        CoordinatorReader, CoordinatorStorage, CoordinatorStorageMode, JsonStorage, SqliteStorage,
    };
    let entries = validate(root, &config.prd_files)?;
    let mut progress = transition::reconcile_locked(root, config)?;
    progress.entries = entries;
    if progress.next > progress.entries.len() {
        return Err(invalid("Invalid PRD queue cursor"));
    }
    let paths = crate::ProjectPaths::from_root(root);
    // Run history and control signals always use SQLite. Task delivery and
    // transition archives must use the same registry as the entry's dispatcher.
    let reader = CoordinatorReader::configured(&paths, Some(config), env)?;
    let storage = SqliteStorage::new(reader.paths().clone());
    let json;
    let registry_store: &(dyn CoordinatorStorage + Sync) =
        if reader.mode == CoordinatorStorageMode::Json {
            json = JsonStorage::new(reader.paths().clone());
            &json
        } else {
            crate::coordinator_storage::coordinator_storage_bootstrap_sqlite_from_json(&paths)?;
            &storage
        };
    continuity::finish_switch(&paths, config, &mut progress)?;
    // A new queue is only prepared in memory by transition reconciliation.
    // Publish it before refreshing concurrent supervised revisions below.
    progress_store::save_refreshed(root, &mut progress)?;
    let mut handled_answers = std::collections::BTreeSet::new();
    while progress.next < progress.entries.len() {
        // A supervisor may publish a reviewed contract while this owner runs
        // another PRD. Do not retain an older queue fingerprint across cycles.
        progress = load(root)?;
        let Some(entry) = progress.entries.get(progress.next).cloned() else {
            break;
        };
        if inspect(&root.join(&entry.path))?.0.fingerprint != entry.fingerprint {
            let reason = format!("PRD changed during execution: {}", entry.path);
            progress.status = "blocked".into();
            progress.reason = Some(reason.clone());
            save(root, &progress)?;
            return Err(invalid(reason));
        }
        prepare_registry_transition(&paths, registry_store, &mut progress, &entry)?;
        // A stopped queue may already contain the complete native wait. Recheck
        // it before spending a run on workers that cannot make progress.
        if progress.status == "blocked" {
            let registry = transition::registry(root, config)?;
            if continuity::parkable(root, &progress, &registry)?
                && continuity::continue_from_wait(&paths, config, &mut progress, &registry, logger)?
            {
                continue;
            }
        }
        recovery::cancel_wait(root)?;
        progress.status = "running".into();
        progress.reason = None;
        save(root, &progress)?;
        let message = format!(
            "PRD {}/{}: {}",
            progress.next + 1,
            progress.entries.len(),
            entry.path
        );
        if let Some(log) = logger {
            log.note(message.clone())?;
        }
        crate::coordinator::helpers::append_coordinator_event_with_severity(
            root,
            EventKind::PrdQueueStarted,
            "-",
            "run",
            "started",
            &message,
            "info",
        )?;
        let mut current_env = env.clone();
        current_env.prd = Some(root.join(&entry.path).display().to_string());
        let run_id = format!(
            "queue-{}-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
            progress.next
        );
        std::env::set_var("COORDINATOR_RUN_ID", &run_id);
        let result = crate::coordinator::engine::fsm::run_single_prd_control_plane(
            root,
            canonical,
            Some(config),
            &current_env,
            logger,
            crate::coordinator::engine::fsm::PrdRunScope::QueueEntry,
        )
        .await;
        let outcome = result.and_then(|_| {
            let run = storage.get_coordinator_run(&run_id)?;
            match run.as_ref() {
                Some(run) if run.status == "stopped_by_user" => {
                    return retain_on_operator_stop(root, run.stop_reason.as_deref());
                }
                Some(run) if run.status == "success" => {}
                _ => return Err(invalid("PRD run did not finish successfully; the remaining queue is preserved.")),
            }
            if storage.get_coordinator_control()?.is_some_and(|control| control.mode != "running") {
                return retain_on_operator_stop(root, None);
            }
            // Graph projections can legitimately change this entry during a run.
            // Only the durable controller updates the persisted queue fingerprint.
            let live_progress=load(root)?;
            let entry=if crate::coordinator::decisions::policy(root)?.enabled { live_progress.entries.iter().find(|e|e.path==entry.path).unwrap_or(&entry) } else { &entry };
            if inspect(&root.join(&entry.path))?.0.fingerprint != entry.fingerprint {
                return Err(invalid(format!("PRD changed during execution: {}; review and reset queue progress before continuing", entry.path)));
            }
            let registry = reader.saved_registry()?;
            let incomplete = incomplete_tasks(&entry, &registry);
            if incomplete.is_empty() {
                // Retire historical checkpoints before the next PRD replaces
                // this registry. Evidence and delivery state remain intact.
                crate::session_store::checkpoints::recovery::maintain(root)?;
                Ok(true)
            } else {
                if budget::pause(root, &mut progress, run.as_ref(), incomplete.len())? {
                    return Ok(false);
                }
                let reasons: Vec<_> = incomplete.iter().map(|id| {
                    match registry.find_task(id) {
                        Some(task) if task.is_merged() => format!(
                            "{id}: merged but gate requires {:?}, recorded {:?}",
                            task.gate.as_ref().map(|gate| gate.required_verdict),
                            task.task_runtime.gate_verdict,
                        ),
                        Some(task) => format!("{id}: {}{}", task.state,
                            task.task_runtime.last_error_message.as_ref().map(|reason| format!(" - {reason}")).unwrap_or_default()),
                        None => format!("{id}: missing from registry"),
                    }
                }).collect();
                Err(invalid(format!(
                    "PRD {} is not fully delivered; queue stopped. Remaining: {}",
                    entry.path,
                    reasons.join("; ")
                )))
            }
        });
        progress = load(root)?;
        let entry = progress.entries[progress.next].clone();
        if matches!(outcome, Ok(false)) {
            return Ok(());
        }
        if let Err(error) = outcome {
            progress.status = "blocked".into();
            if let Some(mut run) = storage.get_coordinator_run(&run_id)? {
                if matches!(run.status.as_str(), "paused" | "stopped_by_user" | "failed") {
                    progress.status = run.status.clone();
                } else if run.status == "success" {
                    // A successful tool run is not necessarily a delivered PRD.
                    // Keep the durable result consumed by clients consistent with the queue.
                    run.status = "blocked".into();
                    run.stop_reason = Some(error.to_string());
                    storage.upsert_coordinator_run(&run)?;
                }
            }
            progress.reason = Some(error.to_string());
            save(root, &progress)?;
            if progress.status == "blocked" {
                let registry = transition::registry(root, config)?;
                if continuity::parkable(root, &progress, &registry)? {
                    if continuity::continue_from_wait(
                        &paths,
                        config,
                        &mut progress,
                        &registry,
                        logger,
                    )? {
                        continue;
                    }
                    if let Some((&oldest, _)) = progress.continuity.parked.first_key_value() {
                        if oldest < progress.next {
                            continuity::switch(
                                &paths,
                                config,
                                &mut progress,
                                registry,
                                oldest,
                                true,
                            )?;
                            continuity::waiting(&paths, config, &mut progress)?;
                            continue;
                        }
                    }
                }
            }
            crate::coordinator::helpers::append_coordinator_event_with_severity(
                root,
                EventKind::PrdQueueStopped,
                "-",
                "run",
                &progress.status,
                &error.to_string(),
                "blocking",
            )?;
            if progress.status == "blocked"
                && canonical
                    .automation
                    .supervisor
                    .as_ref()
                    .cloned()
                    .unwrap_or_default()
                    .auto_restart
                && recovery::arm_blocked_run(&paths, config, &entry, &mut handled_answers)?
            {
                continue;
            }
            return Err(error);
        }
        let completed = reader.saved_registry()?;
        crate::atomic_write(
            &paths,
            &root.join(format!(
                ".macc/state/prd-queue-completed-{}.json",
                progress.next
            )),
            &serde_json::to_vec_pretty(&completed).map_err(|e| invalid(e.to_string()))?,
        )?;
        crate::coordinator::helpers::append_coordinator_event_with_severity(
            root,
            EventKind::PrdQueueCompletedEntry,
            "-",
            "run",
            "success",
            &message,
            "info",
        )?;
        if !progress.continuity.is_empty() {
            let first = continuity::record_delivery(&mut progress);
            if first == progress.entries.len() {
                progress.next = first;
                progress.continuity = Default::default();
                progress.status = "completed".into();
                save(root, &progress)?;
                break;
            }
            let registry = transition::registry(root, config)?;
            let target = continuity::continuation_target(root, &progress, &registry, config)?;
            if let Some(target) = target {
                continuity::switch(&paths, config, &mut progress, registry, target, false)?;
                continue;
            }
            let waiting = progress
                .continuity
                .parked
                .keys()
                .next()
                .copied()
                .unwrap_or(first);
            continuity::switch(&paths, config, &mut progress, registry, waiting, false)?;
            continuity::waiting(&paths, config, &mut progress)?;
            continue;
        }
        progress.next += 1;
        progress.status = if progress.next == progress.entries.len() {
            "completed"
        } else {
            "ready"
        }
        .into();
        save(root, &progress)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_import_keeps_valid_files_and_reports_every_invalid_candidate() {
        let root = tempfile::tempdir().unwrap();
        for (file, content) in [
            ("00-empty.json", r#"{"tasks":[]}"#),
            ("01-valid.json", r#"{"tasks":[{"id":"A"}]}"#),
            ("02-broken.json", "not JSON"),
            ("03-empty-task.json", r#"{"tasks":[{}]}"#),
            ("04-blank-id.json", r#"{"tasks":[{"id":" "}]}"#),
            ("05-duplicate.json", r#"{"tasks":[{"id":"A"}]}"#),
            (
                "06-cycle.json",
                r#"{"tasks":[{"id":"X","dependencies":["Y"]},{"id":"Y","dependencies":["X"]}]}"#,
            ),
            (
                "07-invalid-request.json",
                r#"{"tasks":[{"id":"Q"}],"decision_requests":{}}"#,
            ),
            (
                "08-valid.json",
                r#"{"tasks":[{"id":"B","dependencies":["A"]}]}"#,
            ),
            (
                "09-invalid-gate.json",
                r#"{"tasks":[{"id":"G","gate":{"required_verdict":"maybe"}}]}"#,
            ),
            ("ignored.txt", "not a PRD"),
        ] {
            std::fs::write(root.path().join(file), content).unwrap();
        }
        let before = std::fs::read(root.path().join("00-empty.json")).unwrap();
        let report = import(root.path(), ".", &[]).unwrap();
        assert_eq!(report.files, ["01-valid.json", "08-valid.json"]);
        assert_eq!(
            (report.added, report.skipped, report.warnings.len()),
            (2, 8, 8)
        );
        assert!(report.message().contains("Warning:"));
        assert!(report.message().contains("07-invalid-request.json"));
        assert!(validate(root.path(), &report.files).is_ok());
        assert_eq!(
            before,
            std::fs::read(root.path().join("00-empty.json")).unwrap()
        );
        let again = import(root.path(), ".", &report.files).unwrap();
        assert_eq!(again.files, report.files);
        assert_eq!(again.added, 0);
    }

    #[test]
    fn rejected_single_file_and_all_invalid_folder_preserve_existing_queue() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("existing.json"),
            r#"{"tasks":[{"id":"E"}]}"#,
        )
        .unwrap();
        std::fs::create_dir(root.path().join("invalid")).unwrap();
        std::fs::write(root.path().join("invalid/empty.json"), r#"{"tasks":[]}"#).unwrap();
        let current = vec!["existing.json".into()];
        for input in ["invalid", "invalid/empty.json", "missing.json"] {
            let report = import(root.path(), input, &current).unwrap();
            assert_eq!(report.files, current);
            assert_eq!(report.added, 0);
            assert_eq!(report.warnings.len(), 1);
        }
    }

    #[test]
    fn import_rejects_queue_conflicts_and_invalid_dependencies() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("a.json"),
            r#"{"tasks":[{"id":"A","dependencies":["B"]}]}"#,
        )
        .unwrap();
        std::fs::write(root.path().join("b.json"), r#"{"tasks":[{"id":"B"}]}"#).unwrap();
        std::fs::write(
            root.path().join("bad.json"),
            r#"{"tasks":[{"id":"C","dependencies":[{}]}]}"#,
        )
        .unwrap();
        let report = import(root.path(), ".", &[]).unwrap();
        assert_eq!(report.files, ["a.json"]);
        assert_eq!(report.warnings.len(), 2);
        assert!(report.message().contains("later PRD task B"));
        assert!(validate(root.path(), &report.files).is_ok());
    }

    #[test]
    fn changed_queue_error_names_the_difference_and_the_commands_to_run() {
        let e = |p: &str, f: &str| Entry {
            path: p.into(),
            fingerprint: f.into(),
            task_ids: vec![],
        };
        let message = changed_error(
            &[e("a.json", "1"), e("b.json", "1")],
            &[e("a.json", "2"), e("c.json", "1")],
        )
        .to_string();
        for expected in [
            "PRD queue changed",
            "content modified: a.json",
            "added: c.json",
            "removed: b.json",
            "macc coordinator prds check",
            "macc coordinator prds reset",
        ] {
            assert!(message.contains(expected), "{expected} missing: {message}");
        }
    }

    #[test]
    fn current_prd_follows_the_queue_cursor_and_falls_back_to_the_single_file() {
        let root = tempfile::tempdir().unwrap();
        let single = current(root.path(), None);
        assert_eq!((single.path.as_str(), single.total), ("prd.json", 1));
        assert_eq!(single.label(), "prd.json");
        let config = crate::config::CoordinatorConfig {
            prd_files: vec!["docs/prd/a.prd.json".into(), "docs/prd/b.prd.json".into()],
            ..Default::default()
        };
        assert_eq!(
            current(root.path(), Some(&config)).label(),
            "a.prd.json (1/2)"
        );
        let mut progress = Progress {
            next: 1,
            ..Default::default()
        };
        save(root.path(), &progress).unwrap();
        let second = current(root.path(), Some(&config));
        assert_eq!(second.path, "docs/prd/b.prd.json");
        assert_eq!(second.label(), "b.prd.json (2/2)");
        progress.next = 2;
        save(root.path(), &progress).unwrap();
        let done = current(root.path(), Some(&config));
        assert!(done.completed);
        assert_eq!(done.label(), "b.prd.json (2/2 done)");
    }
    #[test]
    fn cursor_survives_reload_and_explicit_prd_bypasses_queue() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.json"), r#"{"tasks":[{"id":"A"}]}"#).unwrap();
        std::fs::write(root.path().join("b.json"), r#"{"tasks":[{"id":"B"}]}"#).unwrap();
        let config = crate::config::CoordinatorConfig {
            prd_files: vec!["a.json".into(), "b.json".into()],
            ..Default::default()
        };
        let mut progress = Progress {
            entries: validate(root.path(), &config.prd_files).unwrap(),
            next: 1,
            status: "blocked".into(),
            reason: Some("gate pending".into()),
            ..Default::default()
        };
        save(root.path(), &progress).unwrap();
        assert_eq!(
            load(root.path()).unwrap().reason.as_deref(),
            Some("gate pending")
        );
        assert_eq!(
            active_path(root.path(), Some(&config), None).unwrap(),
            root.path().join("b.json")
        );
        assert_eq!(
            active_path(root.path(), Some(&config), Some("override.json")).unwrap(),
            root.path().join("override.json")
        );
        progress.next = 2;
        save(root.path(), &progress).unwrap();
        assert!(active_path(root.path(), Some(&config), None)
            .unwrap_err()
            .to_string()
            .contains("completed"));
        progress.next = 1;
        save(root.path(), &progress).unwrap();
        std::fs::write(
            root.path().join("b.json"),
            r#"{"tasks":[{"id":"B","title":"changed"}]}"#,
        )
        .unwrap();
        assert!(active_path(root.path(), Some(&config), None)
            .unwrap_err()
            .to_string()
            .contains("changed"));
        save(root.path(), &Progress::default()).unwrap();
        assert_eq!(
            active_path(root.path(), Some(&config), None).unwrap(),
            root.path().join("a.json")
        );
    }

    #[test]
    fn refuses_missing_unmerged_and_negative_gate_deliveries() {
        use crate::coordinator::model::{GateVerdict, TaskRegistry};
        let entry = Entry {
            path: "gate.json".into(),
            fingerprint: String::new(),
            task_ids: vec!["G".into()],
        };
        let mut registry: TaskRegistry = serde_json::from_str(r#"{"tasks":[{"id":"G","state":"merged","gate":{},"task_runtime":{"gate_verdict":"rejected"}}]}"#).unwrap();
        assert_eq!(incomplete_tasks(&entry, &registry), vec!["G"]);
        registry.tasks[0].task_runtime.gate_verdict = Some(GateVerdict::Accepted);
        assert!(incomplete_tasks(&entry, &registry).is_empty());
        registry.tasks[0].state = "blocked".into();
        assert_eq!(incomplete_tasks(&entry, &registry), vec!["G"]);
        registry.tasks.clear();
        assert_eq!(incomplete_tasks(&entry, &registry), vec!["G"]);
    }

    #[test]
    fn approved_human_gate_completes_the_prd_but_pending_and_negative_gates_do_not() {
        use crate::coordinator::model::TaskRegistry;
        let entry = Entry {
            path: "fleet.json".into(),
            fingerprint: String::new(),
            task_ids: vec!["FLT-CR-001".into(), "FLT-APP-001".into()],
        };
        let mut registry = TaskRegistry::from_value(&serde_json::json!({"tasks":[
            {"id":"FLT-CR-001","state":"merged"},
            {"id":"FLT-APP-001","state":"approved","gate":{"kind":"human_approval"}}
        ]}))
        .unwrap();
        assert!(incomplete_tasks(&entry, &registry).is_empty());
        for state in ["waiting_approval", "rejected", "expired", "todo", "blocked"] {
            registry.tasks[1].state = state.into();
            assert_eq!(
                incomplete_tasks(&entry, &registry),
                vec!["FLT-APP-001"],
                "{state}"
            );
        }
    }

    #[test]
    fn switching_prds_archives_approved_gates_and_preserves_their_dependencies() {
        use crate::coordinator::model::TaskRegistry;
        use crate::coordinator_storage::{
            CoordinatorStorage, CoordinatorStoragePaths, SqliteStorage,
        };
        use std::collections::BTreeMap;
        let root = tempfile::tempdir().unwrap();
        let paths = crate::ProjectPaths::from_root(root.path());
        let storage = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
        let original = serde_json::json!({"tasks":[
            {"id":"CONTRACT","state":"merged"},
            {"id":"APPROVAL","state":"approved","gate":{"kind":"human_approval"}}
        ]});
        crate::coordinator::state::coordinator_state_registry_save(
            root.path(),
            &BTreeMap::new(),
            &original,
        )
        .unwrap();
        std::fs::write(
            root.path().join("next.json"),
            r#"{"tasks":[{"id":"NEXT","dependencies":["APPROVAL"]}]}"#,
        )
        .unwrap();
        let entry = Entry {
            path: "next.json".into(),
            fingerprint: String::new(),
            task_ids: vec!["NEXT".into()],
        };
        let mut progress = Progress {
            next: 1,
            ..Default::default()
        };
        prepare_registry_transition(&paths, &storage, &mut progress, &entry).unwrap();
        let archive: TaskRegistry = serde_json::from_slice(
            &std::fs::read(root.path().join(".macc/state/prd-queue-registry-1.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(archive.find_task("APPROVAL").unwrap().state, "approved");
        let registry = storage.load_snapshot().unwrap().registry;
        assert!(registry.external_merged_task_ids.contains("CONTRACT"));
        assert!(registry.external_merged_task_ids.contains("APPROVAL"));
        // Sync the next PRD without relying on the queue cursor fallback: the
        // approved gate must survive through the persisted dependency set.
        crate::coordinator::control_plane::sync_registry_from_prd_native(
            root.path(),
            &root.path().join("next.json"),
            None,
        )
        .unwrap();
        let registry = storage.load_snapshot().unwrap().registry;
        assert_eq!(registry.tasks.len(), 1);
        assert!(registry.external_merged_task_ids.contains("APPROVAL"));

        for (state, gate, verdict) in [
            (
                "waiting_approval",
                serde_json::json!({"kind":"human_approval"}),
                serde_json::Value::Null,
            ),
            (
                "rejected",
                serde_json::json!({"kind":"human_approval"}),
                serde_json::Value::Null,
            ),
            (
                "expired",
                serde_json::json!({"kind":"human_approval"}),
                serde_json::Value::Null,
            ),
            (
                "merged",
                serde_json::json!({}),
                serde_json::json!("rejected"),
            ),
        ] {
            let blocked = serde_json::json!({"tasks":[{"id":"GATE","state":state,"gate":gate,"task_runtime":{"gate_verdict":verdict}}]});
            crate::coordinator::state::coordinator_state_registry_save(
                root.path(),
                &BTreeMap::new(),
                &blocked,
            )
            .unwrap();
            let error =
                prepare_registry_transition(&paths, &storage, &mut progress, &entry).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("unfinished work outside this PRD: GATE"),
                "{state}: {error}"
            );
            assert_eq!(load(root.path()).unwrap().status, "blocked");
            assert!(!storage
                .load_snapshot()
                .unwrap()
                .registry
                .external_merged_task_ids
                .contains("GATE"));
        }
    }

    #[test]
    fn directory_import_reports_invalid_inputs_and_preserves_existing_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.json"), r#"{"tasks":[{"id":"A"}]}"#).unwrap();
        std::fs::write(root.path().join("b.json"), "{}").unwrap();
        let files = vec!["a.json".to_string()];
        let report = import(root.path(), ".", &files).unwrap();
        assert_eq!(report.files, files);
        assert_eq!(report.added, 0);
        assert_eq!(report.warnings.len(), 1);
        assert!(report.message().contains("b.json"));
        assert_eq!(files, vec!["a.json"]);
        assert!(!state_path(root.path()).exists());
    }

    #[test]
    fn configured_queue_roundtrips_without_changing_legacy_input() {
        let config: crate::config::CoordinatorConfig =
            serde_json::from_str(r#"{"prd_file":"legacy.json","prd_files":["b.json","a.json"]}"#)
                .unwrap();
        let copy: crate::config::CoordinatorConfig =
            serde_json::from_value(serde_json::to_value(config).unwrap()).unwrap();
        assert_eq!(copy.prd_files, vec!["b.json", "a.json"]);
        assert_eq!(copy.prd_file.as_deref(), Some("legacy.json"));
        assert!(crate::config::CoordinatorConfig::default()
            .prd_files
            .is_empty());
    }

    #[test]
    fn retired_verification_allows_queue_resume_without_granting_dependency_credit() {
        use crate::coordinator::model::TaskRegistry;
        use std::collections::BTreeMap;
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("a.json"),
            r#"{"tasks":[{"id":"A"},{"id":"WINDOWS","decision_disposition":"disabled"}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.path().join("b.json"),
            r#"{"tasks":[{"id":"B","dependencies":["A"]},{"id":"NEEDS-WINDOWS","dependencies":["WINDOWS"]}]}"#,
        )
        .unwrap();
        let mut progress = Progress {
            entries: validate(root.path(), &["a.json".into(), "b.json".into()]).unwrap(),
            next: 1,
            status: "blocked".into(),
            reason: Some(
                "Cannot replace registry with b.json: unfinished work outside this PRD: WINDOWS"
                    .into(),
            ),
            ..Default::default()
        };
        save(root.path(), &progress).unwrap();
        let prior = serde_json::json!({"tasks":[{"id":"A","state":"merged"},
            {"id":"WINDOWS","state":"abandoned","decision_disposition":"disabled",
            "task_runtime":{"decision_quarantine":true,"merge_result_pending":false}}], "external_merged_task_ids":["WINDOWS"]});
        crate::coordinator::state::coordinator_state_registry_save(
            root.path(),
            &BTreeMap::new(),
            &prior,
        )
        .unwrap();
        let paths = crate::ProjectPaths::from_root(root.path());
        let storage = crate::coordinator_storage::SqliteStorage::new(
            crate::coordinator_storage::CoordinatorStoragePaths::from_project_paths(&paths),
        );
        let cfg = crate::config::CoordinatorConfig {
            prd_files: vec!["a.json".into(), "b.json".into()],
            ..Default::default()
        };
        assert!(incomplete_tasks(
            &progress.entries[0],
            &TaskRegistry::from_value(&prior).unwrap()
        )
        .is_empty());
        let entry = progress.entries[1].clone();
        assert_eq!(
            readiness::inspect(&paths, Some(&cfg))
                .unwrap()
                .current
                .position,
            2
        );
        recovery::align_locked(root.path(), &cfg, None).unwrap();
        assert_eq!(load(root.path()).unwrap().next, 1);
        prepare_registry_transition(&paths, &storage, &mut progress, &entry).unwrap();
        let mut without_proof = TaskRegistry::from_value(&prior).unwrap();
        sync_dependencies(root.path(), &root.path().join("b.json"), &mut without_proof).unwrap();
        assert!(!without_proof.external_merged_task_ids.contains("WINDOWS"));
        assert!(!without_proof.external_merged_task_ids.contains("A"));
        std::fs::write(
            root.path().join(".macc/state/prd-queue-completed-0.json"),
            prior.to_string(),
        )
        .unwrap();
        crate::coordinator::control_plane::sync_registry_from_prd_native(
            root.path(),
            &root.path().join("b.json"),
            None,
        )
        .unwrap();
        let value = crate::coordinator::state::coordinator_state_registry_load(
            root.path(),
            &BTreeMap::new(),
        )
        .unwrap();
        let registry = TaskRegistry::from_value(&value).unwrap();
        assert!(registry.external_merged_task_ids.contains("A"));
        assert!(!registry.external_merged_task_ids.contains("WINDOWS"));
        assert_eq!(
            registry.extra["queue_blocked_dependencies"],
            serde_json::json!(["WINDOWS"])
        );
        assert_eq!(registry.tasks.len(), 2);
        assert_eq!(registry.tasks[0].id, "B");
        assert_eq!(registry.tasks[0].state, "todo");
        let dependent = registry.find_task("NEEDS-WINDOWS").unwrap();
        assert_eq!(dependent.state, "blocked");
        assert_eq!(
            dependent.task_runtime.last_error_code.as_deref(),
            Some("E905")
        );
        let git = ["A".to_owned(), "WINDOWS".to_owned()];
        let effective =
            crate::coordinator::task_selector::effective_dependency_ids(&registry, git.iter());
        assert!(effective.contains("A") && !effective.contains("WINDOWS"));
    }

    #[test]
    fn validates_order_and_rejects_duplicate_ids() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.json"), r#"{"tasks":[{"id":"A"}]}"#).unwrap();
        std::fs::write(
            root.path().join("b.json"),
            r#"{"tasks":[{"id":"B","dependencies":["A"]}]}"#,
        )
        .unwrap();
        assert!(validate(root.path(), &["a.json".into(), "b.json".into()]).is_ok());
        assert!(validate(root.path(), &["b.json".into(), "a.json".into()]).is_err());
        assert!(validate(root.path(), &["a.json".into(), "a.json".into()]).is_err());
        assert_eq!(
            import(root.path(), ".", &["a.json".into()]).unwrap().files,
            vec!["a.json", "b.json"]
        );
    }
}
