use crate::config::CoordinatorConfig;
use crate::coordinator::managed_command_registry::{
    list_managed_commands, managed_command_result_dir, managed_command_result_path,
    ManagedCommandKey, ManagedCommandRecord, ManagedCommandRegistry, ManagedCommandStore,
};
use crate::process_ownership::launched_group::{LaunchedGroup, Scope};
use crate::{ensure_embedded_automation_scripts, MaccError, ProjectPaths, Result};
#[cfg(unix)]
use libc;
use std::collections::HashMap;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CoordinatorProcessHandle(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordinatorProcessPoll {
    Running,
    Exited { success: bool, code: Option<i32> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoordinatorStopResult {
    pub targets: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordinatorManagedCommandPoll {
    Idle,
    Running {
        command: String,
        elapsed_secs: u64,
    },
    Exited {
        pid: i32,
        command: String,
        success: bool,
        code: Option<i32>,
        elapsed_secs: u64,
        started_at: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordinatorManagedCommandState {
    Idle,
    Running {
        command: String,
        elapsed_secs: u64,
    },
    Succeeded {
        command: String,
        elapsed_secs: u64,
        /// Human-readable reason when the coordinator stopped intentionally
        /// before all tasks completed (e.g. dispatch limit reached).
        finish_reason: Option<String>,
    },
    Failed {
        command: String,
        elapsed_secs: u64,
        reason: String,
        task_id: Option<String>,
        phase: Option<String>,
    },
}

struct ManagedCoordinatorProcess {
    child: Child,
    group: LaunchedGroup,
}

fn process_table() -> &'static Mutex<HashMap<u64, ManagedCoordinatorProcess>> {
    static TABLE: OnceLock<Mutex<HashMap<u64, ManagedCoordinatorProcess>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn process_id_gen() -> &'static AtomicU64 {
    static ID: OnceLock<AtomicU64> = OnceLock::new();
    ID.get_or_init(|| AtomicU64::new(1))
}

fn local_handles_by_root() -> &'static Mutex<HashMap<String, CoordinatorProcessHandle>> {
    static TABLE: OnceLock<Mutex<HashMap<String, CoordinatorProcessHandle>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn handle_key(paths: &ProjectPaths, kind: &str) -> String {
    format!("{}::{kind}", paths.root.to_string_lossy())
}

fn active_managed_command(
    paths: &ProjectPaths,
) -> Result<Option<crate::coordinator::managed_command_registry::ManagedCommandRecord>> {
    Ok(list_managed_commands(paths)?.into_iter().next())
}

/// A supervisor process is alive for this project (observation only).
pub fn supervisor_is_running(paths: &ProjectPaths) -> bool {
    matches!(
        crate::supervisor::instance::Instance::observed_running(&paths.root),
        Ok(Some(_))
    )
}

/// Clients open on the live view while either loop is at work.
pub fn coordinator_or_supervisor_running(paths: &ProjectPaths) -> bool {
    coordinator_is_running(paths).unwrap_or(false) || supervisor_is_running(paths)
}

/// Observe the coordinator without consuming a managed command's exit result.
pub(crate) fn coordinator_is_running(paths: &ProjectPaths) -> Result<bool> {
    if crate::engine::active_coordinator_pid(paths).is_some() {
        return Ok(true);
    }
    for record in list_managed_commands(paths)? {
        let running = record
            .group
            .as_ref()
            .map_or_else(|| Ok(pid_is_alive(record.pid)), |group| group.is_running())?;
        if running {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn coordinator_start_managed_command_process(
    paths: &ProjectPaths,
    command: &str,
    args: &[String],
    cfg: Option<&CoordinatorConfig>,
    client_id: Option<&str>,
) -> Result<()> {
    coordinator_start_managed_command_process_with_pid(paths, command, args, cfg, client_id)
        .map(|_| ())
}

/// Like `coordinator_start_managed_command_process` but also returns the
/// coordinator child process ID so callers can pass it to the supervisor.
pub fn coordinator_start_managed_command_process_with_pid(
    paths: &ProjectPaths,
    command: &str,
    args: &[String],
    cfg: Option<&CoordinatorConfig>,
    client_id: Option<&str>,
) -> Result<i32> {
    launch_managed(paths, command, args, cfg, client_id).map(|launch| launch.group.leader)
}

/// Keep the spawn identity and clock for callers that supervise startup.
pub fn launch_managed(
    paths: &ProjectPaths,
    command: &str,
    args: &[String],
    cfg: Option<&CoordinatorConfig>,
    client_id: Option<&str>,
) -> Result<ManagedLaunch> {
    let _lock = crate::fs_lock::AdvisoryLock::acquire(
        &paths.root.join(".macc/state/supervisor-intervention.lock"),
        std::time::Duration::ZERO,
        "coordinator launch during supervisor intervention",
    )?;
    start_managed_inner(paths, command, args, cfg, client_id)
}

/// Restart while the caller holds the exclusive intervention lock.
pub fn coordinator_restart_after_intervention(
    paths: &ProjectPaths,
    cfg: Option<&CoordinatorConfig>,
    _lock: &crate::fs_lock::AdvisoryLock,
) -> Result<i32> {
    launch_after_intervention(paths, cfg, _lock).map(|launch| launch.group.leader)
}

/// Capture the launcher generation and monotonic origin at spawn, after
/// potentially expensive preflight and before any readiness observation.
pub struct ManagedLaunch {
    pub group: LaunchedGroup,
    pub started: std::time::Instant,
    pub preparation_timeout: Duration,
}

pub fn launch_after_intervention(
    paths: &ProjectPaths,
    cfg: Option<&CoordinatorConfig>,
    _lock: &crate::fs_lock::AdvisoryLock,
) -> Result<ManagedLaunch> {
    start_managed_inner(paths, "run", &[], cfg, None)
}

fn start_managed_inner(
    paths: &ProjectPaths,
    command: &str,
    args: &[String],
    cfg: Option<&CoordinatorConfig>,
    client_id: Option<&str>,
) -> Result<ManagedLaunch> {
    let key = handle_key(paths, command);
    if command == "run" && crate::engine::active_coordinator_pid(paths).is_some() {
        return Err(MaccError::Validation(
            "The coordinator is already running for this project.".into(),
        ));
    }
    if let CoordinatorManagedCommandPoll::Running { command, .. } =
        coordinator_poll_managed_command_process(paths)?
    {
        return Err(MaccError::Validation(format!(
            "coordinator command '{}' is already running for this project",
            command
        )));
    }

    let (handle, launch) =
        coordinator_start_command_process_with_pid(paths, command, args, cfg, client_id, true)?;
    let pid = launch.group.leader;
    let mut record = ManagedCommandRecord::new(paths, command, pid);
    record.result_expected = true;
    record.group = Some(launch.group.clone());
    if let Err(error) = ManagedCommandRegistry::new(&paths.root).upsert(record) {
        coordinator_stop_command_process(handle, false)?;
        return Err(error);
    }
    local_handles_by_root()
        .lock()
        .map_err(|_| MaccError::Validation("coordinator local handle table lock poisoned".into()))?
        .insert(key, handle);
    Ok(launch)
}

fn remove_completed_instance(paths: &ProjectPaths, record: &ManagedCommandRecord) -> Result<()> {
    ManagedCommandStore::load_and_modify(&paths.root, |store| {
        let key = ManagedCommandKey::new(paths, &record.kind);
        if store.get(key) == Some(record) {
            store.remove(key);
        }
        Ok(())
    })
}

pub fn coordinator_poll_managed_command_process(
    paths: &ProjectPaths,
) -> Result<CoordinatorManagedCommandPoll> {
    let Some(record) = active_managed_command(paths)? else {
        return Ok(CoordinatorManagedCommandPoll::Idle);
    };
    let command = record.kind.clone();
    let elapsed_secs = record.elapsed_secs();
    let key = handle_key(paths, &record.kind);
    let local_handle = local_handles_by_root()
        .lock()
        .map_err(|_| MaccError::Validation("coordinator local handle table lock poisoned".into()))?
        .get(&key)
        .copied();

    let local_handle = local_handle.filter(|handle| {
        process_table().lock().is_ok_and(|table| {
            table
                .get(&handle.0)
                .is_some_and(|local| Some(&local.group) == record.group.as_ref())
        })
    });
    if let Some(handle) = local_handle {
        match coordinator_poll_command_process(handle)? {
            CoordinatorProcessPoll::Running => {
                return Ok(CoordinatorManagedCommandPoll::Running {
                    command,
                    elapsed_secs,
                });
            }
            CoordinatorProcessPoll::Exited { success, code } => {
                remove_completed_instance(paths, &record)?;
                let _ = std::fs::remove_file(managed_command_result_path(
                    &paths.root,
                    &record.kind,
                    record.pid,
                ));
                local_handles_by_root()
                    .lock()
                    .map_err(|_| {
                        MaccError::Validation("coordinator local handle table lock poisoned".into())
                    })?
                    .remove(&key);
                return Ok(CoordinatorManagedCommandPoll::Exited {
                    pid: record.pid,
                    command,
                    success,
                    code,
                    elapsed_secs,
                    started_at: record.started_at,
                });
            }
        }
    }

    if record
        .group
        .as_ref()
        .map_or_else(|| Ok(pid_is_alive(record.pid)), |g| g.is_running())?
    {
        Ok(CoordinatorManagedCommandPoll::Running {
            command,
            elapsed_secs,
        })
    } else {
        let result_path = managed_command_result_path(&paths.root, &record.kind, record.pid);
        let code = std::fs::read_to_string(&result_path)
            .ok()
            .and_then(|raw| raw.trim().parse::<i32>().ok());
        // The exit may be observed hours later (a client opened afterwards):
        // report how long the command ran, not how long ago it started.
        let elapsed_secs = std::fs::metadata(&result_path)
            .and_then(|meta| meta.modified())
            .ok()
            .zip(chrono::DateTime::parse_from_rfc3339(&record.started_at).ok())
            .and_then(|(finished, started)| {
                chrono::DateTime::<chrono::Utc>::from(finished)
                    .signed_duration_since(started)
                    .to_std()
                    .ok()
            })
            .map(|ran| ran.as_secs())
            .unwrap_or(elapsed_secs);
        remove_completed_instance(paths, &record)?;
        let _ = std::fs::remove_file(result_path);
        Ok(CoordinatorManagedCommandPoll::Exited {
            pid: record.pid,
            command,
            success: code == Some(0),
            code,
            elapsed_secs,
            started_at: record.started_at,
        })
    }
}

pub fn coordinator_managed_command_state(
    paths: &ProjectPaths,
) -> Result<CoordinatorManagedCommandState> {
    coordinator_poll_managed_command_state(paths)
}

pub fn coordinator_poll_managed_command_state(
    paths: &ProjectPaths,
) -> Result<CoordinatorManagedCommandState> {
    match coordinator_poll_managed_command_process(paths)? {
        CoordinatorManagedCommandPoll::Idle => Ok(CoordinatorManagedCommandState::Idle),
        CoordinatorManagedCommandPoll::Running {
            command,
            elapsed_secs,
        } => Ok(CoordinatorManagedCommandState::Running {
            command,
            elapsed_secs,
        }),
        CoordinatorManagedCommandPoll::Exited {
            pid,
            command,
            success,
            code,
            elapsed_secs,
            started_at,
        } => {
            if command == "sync" {
                // The managed CLI writes its structured result before the exit record.
                // Never infer a sync failure from an unrelated performer event.
                let path =
                    managed_command_result_path(&paths.root, "sync", pid).with_extension("json");
                let report = std::fs::read(&path).ok().and_then(|bytes| {
                    serde_json::from_slice::<crate::coordinator::commit_reconciler::SyncReport>(
                        &bytes,
                    )
                    .ok()
                });
                let _ = std::fs::remove_file(path);
                let message = report.map(|report| report.to_string());
                if success {
                    return Ok(CoordinatorManagedCommandState::Succeeded {
                        command,
                        elapsed_secs,
                        finish_reason: message,
                    });
                }
                return Ok(CoordinatorManagedCommandState::Failed {
                    command,
                    elapsed_secs,
                    reason: message
                        .or_else(|| super::coordinator_readiness::startup_diagnostic(paths, pid))
                        .unwrap_or_else(|| format!("Sync failed (exit code {code:?})")),
                    task_id: None,
                    phase: None,
                });
            }
            if success {
                let finish_reason = if command == "run" {
                    read_run_finish_reason(paths, &started_at)
                } else {
                    None
                };
                return Ok(CoordinatorManagedCommandState::Succeeded {
                    command,
                    elapsed_secs,
                    finish_reason,
                });
            }
            if command == "run" {
                if let Some(reason) =
                    crate::prd_queue::reporting::managed_handoff_failure(paths, &started_at)?
                {
                    return Ok(CoordinatorManagedCommandState::Failed {
                        command,
                        elapsed_secs,
                        reason,
                        task_id: None,
                        phase: None,
                    });
                }
            }
            let diagnostic = if command == "run" {
                super::coordinator_readiness::startup_diagnostic(paths, pid)
            } else {
                None
            };
            if let Some(reason) = diagnostic
                .as_ref()
                .filter(|s| crate::prd_queue::reporting::is_resource_wait(s))
            {
                return Ok(CoordinatorManagedCommandState::Failed {
                    command,
                    elapsed_secs,
                    reason: reason.clone(),
                    task_id: None,
                    phase: None,
                });
            }
            let failure =
                crate::service::diagnostic::analyze_last_failure_since(paths, &started_at)?;
            let reason = failure
                .as_ref()
                .map(|f| f.message.clone())
                .or(diagnostic)
                .unwrap_or_else(|| {
                    format!(
                        "Coordinator '{}' failed ({})",
                        command,
                        code.map(|v| format!("exit status: {}", v))
                            .unwrap_or_else(|| "unknown exit status".to_string())
                    )
                });
            Ok(CoordinatorManagedCommandState::Failed {
                command,
                elapsed_secs,
                reason,
                task_id: failure.as_ref().and_then(|f| f.task_id.clone()),
                phase: failure.as_ref().and_then(|f| f.phase.clone()),
            })
        }
    }
}

pub fn coordinator_stop_managed_command_process(
    paths: &ProjectPaths,
    graceful: bool,
) -> Result<CoordinatorStopResult> {
    let Some(record) = active_managed_command(paths)? else {
        return Ok(CoordinatorStopResult { targets: 0 });
    };
    let Some(group) = record.group.as_ref() else {
        if pid_is_alive(record.pid) {
            return Err(MaccError::Validation("Coordinator registration has no verifiable launch identity; inspect the legacy process before stopping it manually".into()));
        }
        return Ok(CoordinatorStopResult { targets: 0 });
    };
    if group.leader != record.pid || group.scope != Scope::CoordinatorSession {
        return Err(MaccError::Validation(
            "Coordinator registration has an inconsistent process group".into(),
        ));
    }
    // Polling consumes the exit result and reaps locally owned children.
    let targets = group.stop(graceful, Duration::from_millis(800))?;
    Ok(CoordinatorStopResult { targets })
}

pub fn coordinator_start_command_process(
    paths: &ProjectPaths,
    command: &str,
    args: &[String],
    _cfg: Option<&CoordinatorConfig>,
    client_id: Option<&str>,
) -> Result<CoordinatorProcessHandle> {
    coordinator_start_command_process_with_pid(paths, command, args, _cfg, client_id, false)
        .map(|(handle, _)| handle)
}

/// Propagate the spawning client's ownership identity to the child process.
///
/// Without this the child computes a fresh `cli-<pid>` identity and is rejected
/// by the project lease its own parent holds (`gate_owner_action`), so a TUI or
/// web client that has claimed the lease can never start a coordinator run.
///
/// A blank identity is treated as absent rather than exported as an empty
/// string, which would fail the gate just as surely but far less legibly.
fn apply_client_identity_env(cmd: &mut Command, client_id: Option<&str>) {
    if let Some(client_id) = client_id.map(str::trim).filter(|id| !id.is_empty()) {
        cmd.env("MACC_CLIENT_ID", client_id);
    }
}

fn coordinator_start_command_process_with_pid(
    paths: &ProjectPaths,
    command: &str,
    args: &[String],
    cfg: Option<&CoordinatorConfig>,
    client_id: Option<&str>,
    persist_exit_code: bool,
) -> Result<(CoordinatorProcessHandle, ManagedLaunch)> {
    let root = &paths.root;
    let preparation_timeout = if command == "run" {
        crate::coordinator::decisions::check_applied_response_launch(root)?;
        if crate::git::git_common_dir(root).is_ok() {
            crate::persistent::prepare(root)?;
        }
        // Reject static configuration/storage prerequisites before spawning;
        // the child still verifies live tools before publishing readiness.
        super::preparation::verify_enabled(root)?;
        super::preparation::startup_timeout(root)?
    } else {
        Duration::ZERO
    };
    let mut cmd = if command == "run" {
        let current_exe = std::env::current_exe().map_err(|e| MaccError::Io {
            path: root.to_string_lossy().into(),
            action: "resolve current executable for coordinator command".into(),
            source: e,
        })?;
        let mut cmd = Command::new(current_exe);
        cmd.current_dir(root)
            .arg("--cwd")
            .arg(root)
            .arg("coordinator");
        if let Some(reader) = crate::coordinator_storage::CoordinatorReader::current(root) {
            cmd.arg("--storage-mode").arg(reader.mode.as_str());
        }
        cmd.arg("control-plane-run").arg("--no-tui").args(args);
        apply_reference_policy_args(&mut cmd, cfg);
        cmd
    } else {
        ensure_embedded_automation_scripts(paths)?;
        let script = paths.automation_coordinator_path();
        if !script.exists() {
            return Err(MaccError::Validation(format!(
                "coordinator script not found: {}",
                script.display()
            )));
        }
        let mut cmd = Command::new(script);
        cmd.current_dir(root)
            .arg(command)
            .args(args)
            .env("REPO_DIR", root);
        cmd
    };

    apply_client_identity_env(&mut cmd, client_id);

    if persist_exit_code {
        cmd = wrap_command_with_exit_record(cmd, root, command)?;
    }

    let log_dir = paths.root.join(".macc/log/coordinator");
    std::fs::create_dir_all(&log_dir).map_err(|source| MaccError::Io {
        path: log_dir.display().to_string(),
        action: "create coordinator daemon logs".into(),
        source,
    })?;
    let stderr = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("daemon-stderr.log"))
        .map_err(|source| MaccError::Io {
            path: log_dir.display().to_string(),
            action: "open coordinator daemon stderr".into(),
            source,
        })?;
    cmd.env("MACC_INTERNAL_INVOCATION", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr));

    // Detach from the controlling terminal so the coordinator survives SSH
    // session close.  setsid(2) creates a new session with no controlling
    // terminal; the child becomes the session leader and is no longer in the
    // parent's process group, so SIGHUP on terminal close never reaches it.
    // This applies to all coordinator commands (control-plane-run, dispatch,
    // sync, …) — performers and merge workers inherit the same independence
    // because they are spawned by this child.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid(2) is async-signal-safe. The restriction is that the
        // calling process must not be a process-group leader; a freshly forked
        // child always satisfies this.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let generation = uuid::Uuid::new_v4();
    cmd.env(Scope::CoordinatorSession.env(), generation.to_string());
    let started = std::time::Instant::now();
    let child = cmd.spawn().map_err(|e| MaccError::Io {
        path: root.to_string_lossy().into(),
        action: format!("spawn coordinator command '{}'", command),
        source: e,
    })?;
    let pid = child.id() as i32;

    let id = process_id_gen().fetch_add(1, Ordering::Relaxed);
    let handle = CoordinatorProcessHandle(id);
    let mut table = process_table()
        .lock()
        .map_err(|_| MaccError::Validation("coordinator process table lock poisoned".into()))?;
    let group = LaunchedGroup::from_child(pid, generation, Scope::CoordinatorSession);
    table.insert(
        id,
        ManagedCoordinatorProcess {
            child,
            group: group.clone(),
        },
    );
    Ok((
        handle,
        ManagedLaunch {
            group,
            started,
            preparation_timeout,
        },
    ))
}

fn apply_reference_policy_args(cmd: &mut Command, cfg: Option<&CoordinatorConfig>) {
    let policy = crate::config::CoordinatorConfigResolved::resolve(cfg).reference_branch_preflight;
    if policy.enabled
        && policy.dirty_policy == crate::coordinator::preflight::DirtyReferencePolicy::Allow
    {
        cmd.arg("--allow-dirty-reference");
    }
}

fn wrap_command_with_exit_record(
    command: Command,
    root: &std::path::Path,
    kind: &str,
) -> Result<Command> {
    let result_dir = managed_command_result_dir(root);
    std::fs::create_dir_all(&result_dir).map_err(|e| MaccError::Io {
        path: result_dir.to_string_lossy().into(),
        action: "create managed command result directory".into(),
        source: e,
    })?;

    std::fs::create_dir_all(root.join(".macc/log/coordinator")).map_err(|source| {
        MaccError::Io {
            path: root.display().to_string(),
            action: "create managed command logs".into(),
            source,
        }
    })?;
    let program = command.get_program().to_os_string();
    let args = command
        .get_args()
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    let current_dir = command.get_current_dir().map(ToOwned::to_owned);
    let envs = command
        .get_envs()
        .map(|(key, value)| (key.to_os_string(), value.map(ToOwned::to_owned)))
        .collect::<Vec<_>>();

    let safe_kind: String = kind
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let mut wrapped = Command::new("/bin/sh");
    if let Some(current_dir) = current_dir {
        wrapped.current_dir(current_dir);
    }
    for (key, value) in envs {
        if let Some(value) = value {
            wrapped.env(key, value);
        } else {
            wrapped.env_remove(key);
        }
    }
    wrapped
        .env(
            "MACC_COORDINATOR_LOG_DIR",
            root.join(".macc/log/coordinator"),
        )
        .env("MACC_MANAGED_RESULT_DIR", result_dir)
        .env("MACC_MANAGED_COMMAND_KIND", safe_kind)
        .arg("-c")
        .arg(
            r#"export MACC_COORDINATOR_READY_FILE="$MACC_MANAGED_RESULT_DIR/$MACC_MANAGED_COMMAND_KIND-$$.ready"
result_path="$MACC_MANAGED_RESULT_DIR/$MACC_MANAGED_COMMAND_KIND-$$.exit"
if [ "$MACC_MANAGED_COMMAND_KIND" = run ]; then
    rm -f "$MACC_COORDINATOR_READY_FILE" "$result_path" || exit 1
    printf '%s\n' "$MACC_COORDINATOR_GENERATION" > "$MACC_MANAGED_RESULT_DIR/run-$$.generation" || exit 1
fi
diagnostic_path="$MACC_COORDINATOR_LOG_DIR/run-$$.stderr.log"
(umask 077; : > "$diagnostic_path") || exit 1
if [ "$MACC_MANAGED_COMMAND_KIND" = sync ]; then
    report="$MACC_MANAGED_RESULT_DIR/sync-$$.json"
    (umask 077; : > "$report") || exit 1
    "$@" --json > "$report" 2>"$diagnostic_path"
else
    "$@" 2>"$diagnostic_path"
fi
status=$?
cat "$diagnostic_path" >&2
tmp_path="$result_path.tmp"
printf '%s\n' "$status" > "$tmp_path" && mv "$tmp_path" "$result_path"
exit "$status""#,
        )
        .arg("macc-managed-command")
        .arg(program)
        .args(args);
    Ok(wrapped)
}

pub fn coordinator_poll_command_process(
    handle: CoordinatorProcessHandle,
) -> Result<CoordinatorProcessPoll> {
    let mut table = process_table()
        .lock()
        .map_err(|_| MaccError::Validation("coordinator process table lock poisoned".into()))?;
    let Some(proc_state) = table.get_mut(&handle.0) else {
        return Ok(CoordinatorProcessPoll::Exited {
            success: false,
            code: None,
        });
    };
    let status = proc_state.child.try_wait().map_err(|e| MaccError::Io {
        path: "<process>".into(),
        action: "poll coordinator process".into(),
        source: e,
    })?;
    match status {
        Some(status) => {
            table.remove(&handle.0);
            Ok(CoordinatorProcessPoll::Exited {
                success: status.success(),
                code: status.code(),
            })
        }
        None => Ok(CoordinatorProcessPoll::Running),
    }
}

pub fn coordinator_stop_command_process(
    handle: CoordinatorProcessHandle,
    graceful: bool,
) -> Result<CoordinatorStopResult> {
    let group = process_table()
        .lock()
        .map_err(|_| MaccError::Validation("coordinator process table lock poisoned".into()))?
        .get(&handle.0)
        .map(|p| p.group.clone());
    let targets = match group {
        Some(group) => group.stop(graceful, Duration::from_millis(800))?,
        None => 0,
    };
    coordinator_poll_command_process(handle)?;
    Ok(CoordinatorStopResult { targets })
}

fn pid_is_alive(pid: i32) -> bool {
    crate::process_ownership::process_identity(pid.into()).is_some()
}

/// Explain an intentional stop of the managed run to its observing client.
fn read_run_finish_reason(paths: &ProjectPaths, started_at: &str) -> Option<String> {
    use crate::coordinator_storage::{
        CoordinatorStorage, CoordinatorStoragePaths, JsonStorage, SqliteStorage,
    };
    let storage_paths = CoordinatorStoragePaths::from_project_paths(paths);
    let sqlite = SqliteStorage::new(storage_paths.clone());
    // The durable run reason survives long drains; the original budget event
    // may no longer be in the last twenty events by the time the command exits.
    if let Ok(Some(run)) = sqlite.get_latest_coordinator_run() {
        let current = run
            .stopped_at
            .as_deref()
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .zip(chrono::DateTime::parse_from_rfc3339(started_at).ok())
            .is_some_and(|(stopped, started)| stopped >= started);
        if current && run.status == "stopped_by_user" {
            return run
                .stop_reason
                .or_else(|| Some("Coordinator stopped by operator.".into()));
        }
        if current
            && run.status == "success"
            && run.stop_reason.as_deref() == Some("dispatch limit reached")
        {
            return Some("Stopped: dispatch limit reached. The current PRD and unfinished work are retained. Restart the coordinator to continue.".into());
        }
    }
    let events = if sqlite.has_snapshot_data().unwrap_or(false) {
        sqlite.load_recent_events(20).ok()?
    } else {
        JsonStorage::new(storage_paths).load_snapshot().ok()?.events
    };
    let started_at = chrono::DateTime::parse_from_rfc3339(started_at).ok()?;
    // Scan recent events from this command only for the dispatch-limit marker.
    for event in events.iter().rev().take(20) {
        let in_scope = chrono::DateTime::parse_from_rfc3339(&event.ts)
            .ok()
            .is_some_and(|timestamp| timestamp >= started_at);
        if in_scope && event.event_type == "dispatch_limit_reached" {
            let detail = event.message().unwrap_or("").to_string();
            let dispatched = detail.split_whitespace().find_map(|s| {
                s.strip_prefix("run_total=")
                    .and_then(|v| v.parse::<usize>().ok())
            });
            let max = detail.split_whitespace().find_map(|s| {
                s.strip_prefix("max_dispatch=")
                    .and_then(|v| v.parse::<usize>().ok())
            });
            return Some(match (dispatched, max) {
                (Some(d), Some(m)) => format!(
                    "Stopped: dispatch limit reached ({}/{} tasks dispatched). \
                     Restart the coordinator to continue.",
                    d, m
                ),
                _ => "Stopped: dispatch limit reached. Restart the coordinator to continue."
                    .to_string(),
            });
        }
    }
    None
}

#[cfg(test)]
mod client_identity_tests {
    use super::apply_client_identity_env;
    use std::process::Command;

    #[test]
    fn reviewed_dirty_allowance_reaches_child_preflight() {
        let mut cfg = crate::config::CoordinatorConfig::default();
        for (policy, expected) in [("block", false), ("warn", false), ("allow", true)] {
            cfg.reference_branch_preflight =
                Some(crate::config::ReferenceBranchPreflightConfigRaw {
                    dirty_policy: Some(policy.into()),
                    ..Default::default()
                });
            let mut cmd = Command::new("macc");
            super::apply_reference_policy_args(&mut cmd, Some(&cfg));
            assert_eq!(
                cmd.get_args().any(|a| a == "--allow-dirty-reference"),
                expected
            );
        }
        let mut cmd = Command::new("macc");
        super::apply_reference_policy_args(&mut cmd, None);
        assert_eq!(cmd.get_args().count(), 0);
    }

    fn client_identity_of(cmd: &Command) -> Option<String> {
        cmd.get_envs().find_map(|(k, v)| {
            (k == "MACC_CLIENT_ID").then(|| {
                v.expect("MACC_CLIENT_ID must be set, not cleared")
                    .to_string_lossy()
                    .into_owned()
            })
        })
    }

    #[test]
    fn client_identity_is_exported_to_the_child() {
        let mut cmd = Command::new("true");
        apply_client_identity_env(&mut cmd, Some("tui-18d0428a72195943"));
        assert_eq!(
            client_identity_of(&cmd).as_deref(),
            Some("tui-18d0428a72195943"),
            "the child must inherit the spawning client's identity or it cannot \
             pass the project lease gate its parent already passed"
        );
    }

    #[test]
    fn surrounding_whitespace_is_trimmed() {
        let mut cmd = Command::new("true");
        apply_client_identity_env(&mut cmd, Some("  tui-abc  "));
        assert_eq!(client_identity_of(&cmd).as_deref(), Some("tui-abc"));
    }

    #[test]
    fn absent_identity_sets_nothing() {
        let mut cmd = Command::new("true");
        apply_client_identity_env(&mut cmd, None);
        assert_eq!(client_identity_of(&cmd), None);
    }

    #[test]
    fn blank_identity_is_not_exported_as_empty() {
        for blank in ["", "   ", "\t"] {
            let mut cmd = Command::new("true");
            apply_client_identity_env(&mut cmd, Some(blank));
            assert_eq!(
                client_identity_of(&cmd),
                None,
                "a blank identity must be treated as absent, not exported as an \
                 empty string that fails the gate opaquely (input {blank:?})"
            );
        }
    }
}

#[cfg(test)]
mod managed_command_result_tests {
    use super::{
        coordinator_poll_managed_command_process, wrap_command_with_exit_record,
        CoordinatorManagedCommandPoll,
    };
    use crate::coordinator::managed_command_registry::{
        managed_command_result_dir, managed_command_result_path, upsert_managed_command_with_result,
    };
    use crate::ProjectPaths;

    #[test]
    fn read_only_status_detects_a_live_managed_run_before_dispatch() {
        let root = tempfile::tempdir().expect("temp project");
        let paths = ProjectPaths::from_root(root.path());
        upsert_managed_command_with_result(&paths, "run", std::process::id() as i32)
            .expect("managed record");

        let status = super::super::coordinator_workflow::get_coordinator_status(&paths)
            .expect("read coordinator status");
        assert!(status.running);
        assert_eq!(status.active, 0);
        assert!(!status.supervisor_running);
        assert!(super::coordinator_or_supervisor_running(&paths));
    }

    #[test]
    fn clients_open_on_the_default_page_when_nothing_runs() {
        let root = tempfile::tempdir().expect("temp project");
        let paths = ProjectPaths::from_root(root.path());
        assert!(!super::supervisor_is_running(&paths));
        assert!(!super::coordinator_or_supervisor_running(&paths));
    }

    #[test]
    fn startup_resource_conflict_reports_the_run_log_without_a_phase_retry() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(root.path());
        let pid = 999_999;
        upsert_managed_command_with_result(&paths, "run", pid).unwrap();
        std::fs::create_dir_all(managed_command_result_dir(root.path())).unwrap();
        std::fs::write(managed_command_result_path(root.path(), "run", pid), "1\n").unwrap();
        let logs = paths.macc_dir.join("log/coordinator");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(
            logs.join("run-999999.stderr.log"),
            "Error: MACC-PRD-RESOURCE-WAIT task A awaits device held by B",
        )
        .unwrap();
        assert!(
            matches!(super::coordinator_poll_managed_command_state(&paths).unwrap(),
            super::CoordinatorManagedCommandState::Failed {reason,task_id:None,phase:None,..}
            if reason.contains("run-999999.stderr.log") && reason.contains("device held by B"))
        );
    }

    #[test]
    fn fallback_poll_reads_persisted_exit_code() {
        let root = tempfile::tempdir().expect("temp project");
        let paths = ProjectPaths::from_root(root.path());
        let pid = 999_999;
        upsert_managed_command_with_result(&paths, "reconcile", pid).expect("managed record");
        std::fs::create_dir_all(managed_command_result_dir(root.path())).expect("result directory");
        std::fs::write(
            managed_command_result_path(root.path(), "reconcile", pid),
            "0\n",
        )
        .expect("exit result");

        let poll = coordinator_poll_managed_command_process(&paths).expect("poll");
        assert!(matches!(
            poll,
            CoordinatorManagedCommandPoll::Exited {
                command,
                success: true,
                code: Some(0),
                ..
            } if command == "reconcile"
        ));
    }

    #[test]
    fn fallback_poll_reports_missing_expected_result_as_unknown_failure() {
        let root = tempfile::tempdir().expect("temp project");
        let paths = ProjectPaths::from_root(root.path());
        let pid = 999_999;
        upsert_managed_command_with_result(&paths, "reconcile", pid).expect("managed record");

        let poll = coordinator_poll_managed_command_process(&paths).expect("poll");
        assert!(matches!(
            poll,
            CoordinatorManagedCommandPoll::Exited {
                success: false,
                code: None,
                ..
            }
        ));
    }

    #[test]
    fn managed_sync_preserves_the_branch_report_on_success_and_failure() {
        use super::{coordinator_poll_managed_command_state, CoordinatorManagedCommandState};
        for (code, outcome, status) in [(0, "success", "merged"), (9, "failed", "conflict")] {
            let root = tempfile::tempdir().unwrap();
            let paths = ProjectPaths::from_root(root.path());
            let json = serde_json::json!({
                "reference_branch":"main", "outcome":outcome,
                "branches":[{"branch":"topic","status":status,"paths":["a b.txt"],
                  "discovered_task_ids":["A"],"merged_task_ids":[]}]
            });
            let mut command = std::process::Command::new("/bin/sh");
            command
                .arg("-c")
                .arg(format!(
                    r#"test "$1" = --json || exit 2
echo '{json}'
exit {code}"#
                ))
                .arg("sync");
            let mut child = wrap_command_with_exit_record(command, root.path(), "sync")
                .unwrap()
                .spawn()
                .unwrap();
            let pid = child.id() as i32;
            assert_eq!(child.wait().unwrap().code(), Some(code));
            upsert_managed_command_with_result(&paths, "sync", pid).unwrap();
            let message = match coordinator_poll_managed_command_state(&paths).unwrap() {
                CoordinatorManagedCommandState::Failed {
                    reason,
                    task_id: None,
                    ..
                } if code != 0 => reason,
                CoordinatorManagedCommandState::Succeeded {
                    finish_reason: Some(text),
                    ..
                } if code == 0 => text,
                other => panic!("{other:?}"),
            };
            assert!(
                message.contains("topic")
                    && message.contains("a b.txt")
                    && message.contains(status),
                "{message}"
            );
            assert!(!managed_command_result_path(root.path(), "sync", pid)
                .with_extension("json")
                .exists());
        }
    }

    #[test]
    fn wrapper_persists_the_real_child_exit_code_before_exit() {
        let root = tempfile::tempdir().expect("temp project");
        let mut command = std::process::Command::new("/bin/sh");
        command.arg("-c").arg("echo probe-failure >&2; exit 7");
        let mut wrapped =
            wrap_command_with_exit_record(command, root.path(), "reconcile").expect("wrap command");
        let mut child = wrapped.spawn().expect("spawn wrapped command");
        let pid = child.id() as i32;
        let status = child.wait().expect("wait for wrapper");

        assert_eq!(status.code(), Some(7));
        let persisted =
            std::fs::read_to_string(managed_command_result_path(root.path(), "reconcile", pid))
                .expect("persisted exit code");
        assert_eq!(persisted.trim(), "7");
        let diagnostic = root
            .path()
            .join(format!(".macc/log/coordinator/run-{pid}.stderr.log"));
        assert_eq!(
            std::fs::read_to_string(diagnostic).unwrap().trim(),
            "probe-failure"
        );
    }
}
