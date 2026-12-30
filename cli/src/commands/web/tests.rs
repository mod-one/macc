#[path = "event_cursor_tests.rs"]
mod event_cursor_tests;
#[path = "hooks_tests.rs"]
mod hooks_tests;
#[path = "o2_api_tests.rs"]
mod o2_api_tests;
#[path = "queue_transition_tests.rs"]
mod queue_transition_tests;
#[path = "registry_phase_tests.rs"]
mod registry_phase_tests;
#[path = "registry_writer_tests.rs"]
mod registry_writer_tests;
#[path = "sessions_api_tests.rs"]
mod sessions_api_tests;
use super::*;
use crate::commands::AppContext;
use crate::test_support::{run_git_ok, run_git_ok_with_env};
use axum::response::IntoResponse;
use macc_core::config::CanonicalConfig;
use macc_core::config::WebAssetsMode;
use macc_core::coordinator::model::{Task, TaskRegistry, TaskWorktree};
use macc_core::coordinator::task_selector::SelectedTask;
use macc_core::coordinator::COORDINATOR_EVENT_SCHEMA_VERSION;
use macc_core::coordinator::{CoordinatorEventPayload, CoordinatorEventRecord, RuntimeStatus};
use macc_core::coordinator_storage::{
    CoordinatorSnapshot, CoordinatorStorage, CoordinatorStoragePaths, SqliteStorage,
};
use macc_core::doctor::{ToolCheck, ToolStatus};
use macc_core::engine::CoordinatorEvent;
use macc_core::resolve::CliOverrides;
use macc_core::service::coordinator_workflow::{
    coordinator_execute_command as execute_coordinator_workflow_command, CoordinatorCommand,
    CoordinatorCommandRequest, CoordinatorCommandResult, CoordinatorStatus,
};
use macc_core::service::interaction::InteractionHandler;
use macc_core::tool::spec::{CheckSeverity, DoctorCheckKind};
use macc_core::TestEngine;
use macc_core::{MaccError, ProjectPaths, Result};
use std::fs;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn temp_root(label: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time")
        .as_nanos();
    std::env::temp_dir().join(format!("macc-web-{}-{}", label, nanos))
}

fn apply_test_guard() -> MutexGuard<'static, ()> {
    static GUARD: OnceLock<Mutex<()>> = OnceLock::new();
    // Use unwrap_or_else so that a panic in one test does not poison the mutex
    // and cascade failures into every subsequent test that acquires this guard.
    // Mutex<()> has no meaningful protected state, so recovery is always safe.
    GUARD
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn write_test_config(root: &std::path::Path) {
    let paths = ProjectPaths::from_root(root);
    fs::create_dir_all(paths.config_path.parent().expect("config dir")).expect("mkdir config");
    let mut canonical = CanonicalConfig::default();
    canonical.settings.offline = true;
    let yaml = canonical.to_yaml().expect("serialize config");
    fs::write(&paths.config_path, yaml).expect("write config");
}

fn write_test_config_with_tools(root: &std::path::Path, tools: Vec<String>) {
    let paths = ProjectPaths::from_root(root);
    fs::create_dir_all(paths.config_path.parent().expect("config dir")).expect("mkdir config");
    let mut canonical = CanonicalConfig::default();
    canonical.tools.enabled = tools;
    canonical.settings.offline = true;
    let yaml = canonical.to_yaml().expect("serialize config");
    fs::write(&paths.config_path, yaml).expect("write config");
}

fn write_test_config_with_port(root: &std::path::Path, port: u16) {
    let paths = ProjectPaths::from_root(root);
    fs::create_dir_all(paths.config_path.parent().expect("config dir")).expect("mkdir config");
    let mut canonical = CanonicalConfig::default();
    canonical.settings.web_port = Some(port);
    let yaml = canonical.to_yaml().expect("serialize config");
    fs::write(&paths.config_path, yaml).expect("write config");
}

fn write_test_config_with_assets_mode(root: &std::path::Path, assets_mode: WebAssetsMode) {
    let paths = ProjectPaths::from_root(root);
    fs::create_dir_all(paths.config_path.parent().expect("config dir")).expect("mkdir config");
    let mut canonical = CanonicalConfig::default();
    canonical.settings.web_assets = Some(assets_mode);
    let yaml = canonical.to_yaml().expect("serialize config");
    fs::write(&paths.config_path, yaml).expect("write config");
}

fn write_test_dist_assets(root: &std::path::Path) {
    let dist_dir = root.join("web").join("dist").join("assets");
    fs::create_dir_all(&dist_dir).expect("mkdir dist assets");
    fs::write(
        root.join("web").join("dist").join("index.html"),
        "<!doctype html><html><body>dist web</body></html>",
    )
    .expect("write index");
    fs::write(dist_dir.join("app.js"), "console.log('dist');").expect("write asset");
}

fn init_git_repo(root: &Path) {
    fs::create_dir_all(root).expect("create repo root");
    run_git_ok(root, &["init", "-b", "main"]);
    run_git_ok(root, &["config", "user.name", "MACC Test"]);
    run_git_ok(root, &["config", "user.email", "macc@example.com"]);
}

fn commit_file(
    root: &Path,
    file_name: &str,
    contents: &str,
    subject: &str,
    body: &str,
    timestamp: &str,
) {
    fs::write(root.join(file_name), contents).expect("write file");
    run_git_ok(root, &["add", file_name]);
    let envs = [
        ("GIT_AUTHOR_DATE", timestamp),
        ("GIT_COMMITTER_DATE", timestamp),
    ];
    if body.is_empty() {
        run_git_ok_with_env(root, &["commit", "-m", subject], &envs);
    } else {
        run_git_ok_with_env(root, &["commit", "-m", subject, "-m", body], &envs);
    }
}

fn merge_branch(root: &Path, branch: &str, subject: &str, body: &str, timestamp: &str) {
    let envs = [
        ("GIT_AUTHOR_DATE", timestamp),
        ("GIT_COMMITTER_DATE", timestamp),
    ];
    if body.is_empty() {
        run_git_ok_with_env(root, &["merge", "--no-ff", branch, "-m", subject], &envs);
    } else {
        run_git_ok_with_env(
            root,
            &["merge", "--no-ff", branch, "-m", subject, "-m", body],
            &envs,
        );
    }
}

fn build_git_graph_repo(root: &Path) {
    init_git_repo(root);
    commit_file(
        root,
        "base.txt",
        "base\n",
        "feat: WEB2-BE-GIT-001 - base commit",
        "[macc:task WEB2-BE-GIT-001]",
        "2026-03-18T10:00:00Z",
    );
    run_git_ok(root, &["checkout", "-b", "feature/web-graph"]);
    commit_file(
        root,
        "feature.txt",
        "feature\n",
        "feat: WEB2-BE-GIT-002 - feature commit",
        "[macc:task WEB2-BE-GIT-002]",
        "2026-03-18T11:00:00Z",
    );
    run_git_ok(root, &["checkout", "main"]);
    commit_file(
        root,
        "main.txt",
        "main\n",
        "chore: WEB2-BE-GIT-003 - main commit",
        "[macc:task WEB2-BE-GIT-003]",
        "2026-03-18T12:00:00Z",
    );
    merge_branch(
        root,
        "feature/web-graph",
        "macc: merge task WEB2-BE-GIT-002",
        "[macc:task WEB2-BE-GIT-002]\n[macc:merge true]",
        "2026-03-18T13:00:00Z",
    );
}

fn test_web_state(
    root: &std::path::Path,
    engine: SharedEngine,
    assets_mode: WebAssetsMode,
) -> WebState {
    WebState {
        engine,
        paths: ProjectPaths::from_root(root),
        assets_mode,
        tail_stream_limiter: logs::TailStreamLimiter::default(),
        terminal_sessions: terminal::TerminalSessionStore::default(),
        coordinator_lease_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        registered_process_guard: None,
    }
}

fn claim_web_project_lease(root: &Path, client_id: &str) {
    let handle = macc_core::process_ownership::ProcessHandle {
        kind: macc_core::process_ownership::ProcessKind::Coordinator,
        project_root: root.to_path_buf(),
        pid: Some(std::process::id() as i32),
    };
    macc_core::service::process_ownership::register_process(root, handle.clone())
        .expect("register coordinator");
    let now = chrono::Utc::now().to_rfc3339();
    macc_core::service::process_ownership::claim_owner(
        root,
        &handle,
        macc_core::process_ownership::ClientIdentity {
            client_id: client_id.to_string(),
            kind: macc_core::process_ownership::ClientKind::Web,
            connected_at: now.clone(),
            last_heartbeat: now,
        },
    )
    .expect("claim project lease");
}

fn read_ops_log_entries(root: &Path) -> Vec<serde_json::Value> {
    let path = ProjectPaths::from_root(root)
        .root
        .join(".macc")
        .join("log")
        .join("ops.jsonl");
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => panic!("read ops log: {}", err),
    };

    raw.lines()
        .map(|line| serde_json::from_str(line).expect("valid audit json line"))
        .collect()
}

fn write_registry_snapshot(root: &Path, snapshot: &CoordinatorSnapshot) {
    let project_paths = ProjectPaths::from_root(root);
    let storage_paths = CoordinatorStoragePaths::from_project_paths(&project_paths);
    SqliteStorage::new(storage_paths)
        .save_snapshot(snapshot)
        .expect("save registry snapshot");
}

fn registry_task(id: &str, title: &str, state: &str, tool: Option<&str>) -> Task {
    Task {
        id: id.to_string(),
        title: Some(title.to_string()),
        priority: Some("P1".to_string()),
        state: state.to_string(),
        tool: tool.map(ToString::to_string),
        ..Task::default()
    }
}

fn registry_event(task_id: &str, event_id: &str, event_type: &str) -> CoordinatorEventRecord {
    CoordinatorEventRecord {
        ingest_cursor: None,
        schema_version: COORDINATOR_EVENT_SCHEMA_VERSION.to_string(),
        event_id: event_id.to_string(),
        run_id: Some("run-1".to_string()),
        coordinator_epoch: None,
        claim_id: None,
        seq: 1,
        ts: "2026-03-20T12:00:00Z".to_string(),
        source: "coordinator:web".to_string(),
        task_id: Some(task_id.to_string()),
        event_type: event_type.to_string(),
        phase: Some("dev".to_string()),
        status: "ok".to_string(),
        detail: Some(format!("{event_type} for {task_id}")),
        msg: None,
        payload: CoordinatorEventPayload::from(serde_json::json!({
            "message": format!("{event_type} for {task_id}")
        }))
        .into_value(),
        extra: Default::default(),
    }
}

struct WebTestEngine {
    // This test double intentionally overrides a small subset of Engine behavior
    // (coordinator command execution/process control, doctor snapshots, and
    // fixture plan generation) to make web handler tests deterministic.
    // All other behavior delegates to `inner` to stay aligned with production.
    inner: TestEngine,
    use_fixture_plan_from_overrides: bool,
    real_tool_cooldown_commands: bool,
    plan_result:
        std::sync::Mutex<Option<std::result::Result<macc_core::plan::ActionPlan, MaccError>>>,
    run_result: std::sync::Mutex<Option<std::result::Result<CoordinatorCommandResult, MaccError>>>,
    managed_run_result: std::sync::Mutex<Option<std::result::Result<(), MaccError>>>,
    worktree_run_result: std::sync::Mutex<Option<std::result::Result<(), MaccError>>>,
    worktree_run_calls: std::sync::Mutex<Vec<String>>,
    cleanup_result: std::sync::Mutex<Option<std::result::Result<(), MaccError>>>,
    stop_result: std::sync::Mutex<Option<std::result::Result<(), MaccError>>>,
    resume_result: std::sync::Mutex<Option<std::result::Result<(), MaccError>>>,
    doctor_snapshots: std::sync::Mutex<Option<Vec<Vec<ToolCheck>>>>,
    doctor_fix_result: std::sync::Mutex<Option<std::result::Result<(), MaccError>>>,
    coordinator_events: std::sync::Mutex<Vec<Vec<CoordinatorEvent>>>,
}

impl WebTestEngine {
    fn new(result: std::result::Result<CoordinatorCommandResult, MaccError>) -> Self {
        Self {
            inner: TestEngine::with_fixtures(),
            use_fixture_plan_from_overrides: false,
            real_tool_cooldown_commands: false,
            plan_result: std::sync::Mutex::new(None),
            run_result: std::sync::Mutex::new(Some(result)),
            managed_run_result: std::sync::Mutex::new(None),
            worktree_run_result: std::sync::Mutex::new(Some(Ok(()))),
            worktree_run_calls: std::sync::Mutex::new(Vec::new()),
            cleanup_result: std::sync::Mutex::new(Some(Ok(()))),
            stop_result: std::sync::Mutex::new(Some(Ok(()))),
            resume_result: std::sync::Mutex::new(Some(Ok(()))),
            doctor_snapshots: std::sync::Mutex::new(None),
            doctor_fix_result: std::sync::Mutex::new(None),
            coordinator_events: std::sync::Mutex::new(vec![Vec::new()]),
        }
    }

    fn with_cleanup_result(result: std::result::Result<(), MaccError>) -> Self {
        Self {
            inner: TestEngine::with_fixtures(),
            use_fixture_plan_from_overrides: false,
            real_tool_cooldown_commands: false,
            plan_result: std::sync::Mutex::new(None),
            run_result: std::sync::Mutex::new(Some(Ok(CoordinatorCommandResult::default()))),
            managed_run_result: std::sync::Mutex::new(None),
            worktree_run_result: std::sync::Mutex::new(Some(Ok(()))),
            worktree_run_calls: std::sync::Mutex::new(Vec::new()),
            cleanup_result: std::sync::Mutex::new(Some(result)),
            stop_result: std::sync::Mutex::new(Some(Ok(()))),
            resume_result: std::sync::Mutex::new(Some(Ok(()))),
            doctor_snapshots: std::sync::Mutex::new(None),
            doctor_fix_result: std::sync::Mutex::new(None),
            coordinator_events: std::sync::Mutex::new(vec![Vec::new()]),
        }
    }

    fn with_stop_result(result: std::result::Result<(), MaccError>) -> Self {
        Self {
            inner: TestEngine::with_fixtures(),
            use_fixture_plan_from_overrides: false,
            real_tool_cooldown_commands: false,
            plan_result: std::sync::Mutex::new(None),
            run_result: std::sync::Mutex::new(Some(Ok(CoordinatorCommandResult::default()))),
            managed_run_result: std::sync::Mutex::new(None),
            worktree_run_result: std::sync::Mutex::new(Some(Ok(()))),
            worktree_run_calls: std::sync::Mutex::new(Vec::new()),
            cleanup_result: std::sync::Mutex::new(Some(Ok(()))),
            stop_result: std::sync::Mutex::new(Some(result)),
            resume_result: std::sync::Mutex::new(Some(Ok(()))),
            doctor_snapshots: std::sync::Mutex::new(None),
            doctor_fix_result: std::sync::Mutex::new(None),
            coordinator_events: std::sync::Mutex::new(vec![Vec::new()]),
        }
    }

    fn with_resume_result(result: std::result::Result<(), MaccError>) -> Self {
        Self {
            inner: TestEngine::with_fixtures(),
            use_fixture_plan_from_overrides: false,
            real_tool_cooldown_commands: false,
            plan_result: std::sync::Mutex::new(None),
            run_result: std::sync::Mutex::new(Some(Ok(CoordinatorCommandResult::default()))),
            managed_run_result: std::sync::Mutex::new(None),
            worktree_run_result: std::sync::Mutex::new(Some(Ok(()))),
            worktree_run_calls: std::sync::Mutex::new(Vec::new()),
            cleanup_result: std::sync::Mutex::new(Some(Ok(()))),
            stop_result: std::sync::Mutex::new(Some(Ok(()))),
            resume_result: std::sync::Mutex::new(Some(result)),
            doctor_snapshots: std::sync::Mutex::new(None),
            doctor_fix_result: std::sync::Mutex::new(None),
            coordinator_events: std::sync::Mutex::new(vec![Vec::new()]),
        }
    }

    fn with_event_snapshots(event_snapshots: Vec<Vec<CoordinatorEvent>>) -> Self {
        Self {
            inner: TestEngine::with_fixtures(),
            use_fixture_plan_from_overrides: false,
            real_tool_cooldown_commands: false,
            plan_result: std::sync::Mutex::new(None),
            run_result: std::sync::Mutex::new(Some(Ok(CoordinatorCommandResult::default()))),
            managed_run_result: std::sync::Mutex::new(None),
            worktree_run_result: std::sync::Mutex::new(Some(Ok(()))),
            worktree_run_calls: std::sync::Mutex::new(Vec::new()),
            cleanup_result: std::sync::Mutex::new(Some(Ok(()))),
            stop_result: std::sync::Mutex::new(Some(Ok(()))),
            resume_result: std::sync::Mutex::new(Some(Ok(()))),
            doctor_snapshots: std::sync::Mutex::new(None),
            doctor_fix_result: std::sync::Mutex::new(None),
            coordinator_events: std::sync::Mutex::new(event_snapshots),
        }
    }

    fn with_doctor_snapshots(
        snapshots: Vec<Vec<ToolCheck>>,
        fix_result: std::result::Result<(), MaccError>,
    ) -> Self {
        Self {
            inner: TestEngine::with_fixtures(),
            use_fixture_plan_from_overrides: false,
            real_tool_cooldown_commands: false,
            plan_result: std::sync::Mutex::new(None),
            run_result: std::sync::Mutex::new(Some(Ok(CoordinatorCommandResult::default()))),
            managed_run_result: std::sync::Mutex::new(None),
            worktree_run_result: std::sync::Mutex::new(Some(Ok(()))),
            worktree_run_calls: std::sync::Mutex::new(Vec::new()),
            cleanup_result: std::sync::Mutex::new(Some(Ok(()))),
            stop_result: std::sync::Mutex::new(Some(Ok(()))),
            resume_result: std::sync::Mutex::new(Some(Ok(()))),
            doctor_snapshots: std::sync::Mutex::new(Some(snapshots)),
            doctor_fix_result: std::sync::Mutex::new(Some(fix_result)),
            coordinator_events: std::sync::Mutex::new(vec![Vec::new()]),
        }
    }

    fn with_worktree_run_result(result: std::result::Result<(), MaccError>) -> Self {
        Self {
            inner: TestEngine::with_fixtures(),
            use_fixture_plan_from_overrides: false,
            real_tool_cooldown_commands: false,
            plan_result: std::sync::Mutex::new(None),
            run_result: std::sync::Mutex::new(Some(Ok(CoordinatorCommandResult::default()))),
            managed_run_result: std::sync::Mutex::new(None),
            worktree_run_result: std::sync::Mutex::new(Some(result)),
            worktree_run_calls: std::sync::Mutex::new(Vec::new()),
            cleanup_result: std::sync::Mutex::new(Some(Ok(()))),
            stop_result: std::sync::Mutex::new(Some(Ok(()))),
            resume_result: std::sync::Mutex::new(Some(Ok(()))),
            doctor_snapshots: std::sync::Mutex::new(None),
            doctor_fix_result: std::sync::Mutex::new(None),
            coordinator_events: std::sync::Mutex::new(vec![Vec::new()]),
        }
    }

    fn with_real_tool_cooldown_commands() -> Self {
        Self {
            inner: TestEngine::with_fixtures(),
            use_fixture_plan_from_overrides: false,
            real_tool_cooldown_commands: true,
            plan_result: std::sync::Mutex::new(None),
            run_result: std::sync::Mutex::new(Some(Ok(CoordinatorCommandResult::default()))),
            managed_run_result: std::sync::Mutex::new(None),
            worktree_run_result: std::sync::Mutex::new(Some(Ok(()))),
            worktree_run_calls: std::sync::Mutex::new(Vec::new()),
            cleanup_result: std::sync::Mutex::new(Some(Ok(()))),
            stop_result: std::sync::Mutex::new(Some(Ok(()))),
            resume_result: std::sync::Mutex::new(Some(Ok(()))),
            doctor_snapshots: std::sync::Mutex::new(None),
            doctor_fix_result: std::sync::Mutex::new(None),
            coordinator_events: std::sync::Mutex::new(vec![Vec::new()]),
        }
    }

    fn with_managed_run_result(result: std::result::Result<(), MaccError>) -> Self {
        Self {
            managed_run_result: std::sync::Mutex::new(Some(result)),
            ..Self::new(Ok(CoordinatorCommandResult::default()))
        }
    }

    fn worktree_run_calls(&self) -> Vec<String> {
        self.worktree_run_calls.lock().expect("lock").clone()
    }
}

impl macc_core::engine::Engine for WebTestEngine {
    fn list_tools(
        &self,
        paths: &ProjectPaths,
    ) -> (
        Vec<macc_core::ToolDescriptor>,
        Vec<macc_core::tool::ToolDiagnostic>,
    ) {
        self.inner.list_tools(paths)
    }

    fn doctor(&self, paths: &ProjectPaths) -> Vec<macc_core::doctor::ToolCheck> {
        let mut snapshots = self.doctor_snapshots.lock().expect("lock");
        if let Some(snapshots) = snapshots.as_mut() {
            if snapshots.len() > 1 {
                return snapshots.remove(0);
            }
            if let Some(last) = snapshots.first() {
                return last.clone();
            }
        }
        self.inner.doctor(paths)
    }

    fn plan(
        &self,
        paths: &ProjectPaths,
        config: &macc_core::config::CanonicalConfig,
        materialized_units: &[macc_core::resolve::MaterializedFetchUnit],
        overrides: &macc_core::resolve::CliOverrides,
    ) -> Result<macc_core::plan::ActionPlan> {
        if let Some(result) = self.plan_result.lock().expect("lock").take() {
            return result;
        }
        if self.use_fixture_plan_from_overrides {
            let tool_ids = overrides
                .tools
                .clone()
                .filter(|tools| !tools.is_empty())
                .unwrap_or_else(|| config.tools.enabled.clone());
            let mut plan = macc_core::plan::ActionPlan::new();
            for tool_id in tool_ids {
                plan.add_action(macc_core::plan::Action::WriteFile {
                    path: format!("{tool_id}-output.txt"),
                    content: format!("fixture content for {tool_id}\n").into_bytes(),
                    scope: macc_core::plan::Scope::Project,
                });
            }
            plan.normalize();
            return Ok(plan);
        }
        self.inner
            .plan(paths, config, materialized_units, overrides)
    }

    fn plan_operations(
        &self,
        paths: &ProjectPaths,
        plan: &macc_core::plan::ActionPlan,
    ) -> Vec<macc_core::plan::PlannedOp> {
        self.inner.plan_operations(paths, plan)
    }

    fn apply(
        &self,
        paths: &ProjectPaths,
        plan: &mut macc_core::plan::ActionPlan,
        allow_user_scope: bool,
    ) -> Result<macc_core::ApplyReport> {
        self.inner.apply(paths, plan, allow_user_scope)
    }

    fn builtin_agents(&self) -> Vec<macc_core::catalog::Agent> {
        self.inner.builtin_agents()
    }

    fn coordinator_execute_command(
        &self,
        paths: &ProjectPaths,
        command: CoordinatorCommand,
        request: CoordinatorCommandRequest<'_>,
    ) -> Result<CoordinatorCommandResult> {
        if self.real_tool_cooldown_commands
            && matches!(
                command,
                CoordinatorCommand::ToolCooldownList
                    | CoordinatorCommand::ToolCooldownSet { .. }
                    | CoordinatorCommand::ToolCooldownClear { .. }
            )
        {
            return execute_coordinator_workflow_command(&self.inner, paths, command, request);
        }
        if matches!(command, CoordinatorCommand::Stop { .. }) {
            return self
                .stop_result
                .lock()
                .expect("lock")
                .take()
                .unwrap_or(Ok(()))
                .map(|_| CoordinatorCommandResult::default());
        }
        self.run_result
            .lock()
            .expect("lock")
            .take()
            .unwrap_or_else(|| Ok(CoordinatorCommandResult::default()))
    }

    fn coordinator_launch_review(
        &self,
        paths: &ProjectPaths,
    ) -> Result<macc_core::service::launch_review::LaunchReview> {
        Ok(macc_core::service::launch_review::LaunchReview {
            revision: "review-1".into(),
            project: paths.root.display().to_string(),
            task_source: "fixture PRD".into(),
            ..Default::default()
        })
    }
    fn coordinator_launch_confirmed(
        &self,
        paths: &ProjectPaths,
        decision: &macc_core::service::launch_review::LaunchDecision,
        client_id: Option<&str>,
    ) -> Result<()> {
        if !decision.confirmed || decision.revision != "review-1" {
            return Err(MaccError::Validation(
                "Launch review is not confirmed or is stale.".into(),
            ));
        }
        self.coordinator_start_managed_command_process(
            paths,
            &macc_core::service::coordinator_workflow::CoordinatorCommand::Run,
            None,
            client_id,
        )
    }

    fn coordinator_start_managed_command_process(
        &self,
        _paths: &ProjectPaths,
        _command: &macc_core::service::coordinator_workflow::CoordinatorCommand,
        _cfg: Option<&macc_core::config::CoordinatorConfig>,
        _client_id: Option<&str>,
    ) -> Result<()> {
        self.managed_run_result
            .lock()
            .expect("lock")
            .take()
            .unwrap_or_else(|| Ok(()))
    }

    fn coordinator_stop(&self, _repo_root: &std::path::Path, _reason: &str) -> Result<()> {
        self.stop_result
            .lock()
            .expect("lock")
            .take()
            .unwrap_or_else(|| Ok(()))
    }

    fn coordinator_cleanup(&self, _paths: &ProjectPaths) -> Result<()> {
        self.cleanup_result
            .lock()
            .expect("lock")
            .take()
            .unwrap_or_else(|| Ok(()))
    }

    fn coordinator_resume(&self, _repo_root: &std::path::Path) -> Result<()> {
        self.resume_result
            .lock()
            .expect("lock")
            .take()
            .unwrap_or_else(|| Ok(()))
    }

    fn worktree_run_task(&self, _paths: &ProjectPaths, id: &str) -> Result<()> {
        self.worktree_run_calls
            .lock()
            .expect("lock")
            .push(id.to_string());
        self.worktree_run_result
            .lock()
            .expect("lock")
            .take()
            .unwrap_or_else(|| Ok(()))
    }

    fn collect_diagnostic_findings(
        &self,
        _paths: &ProjectPaths,
        _max_parallel: u32,
    ) -> Vec<macc_core::doctor::DiagnosticFinding> {
        Vec::new()
    }

    fn get_coordinator_events(&self, _paths: &ProjectPaths) -> Result<Vec<CoordinatorEvent>> {
        let mut snapshots = self.coordinator_events.lock().expect("lock");
        let snapshot = if snapshots.len() > 1 {
            snapshots.remove(0)
        } else {
            snapshots.first().cloned().unwrap_or_default()
        };
        Ok(snapshot)
    }

    fn project_run_doctor(
        &self,
        paths: &ProjectPaths,
        fix: bool,
        interaction: &dyn InteractionHandler,
    ) -> Result<()> {
        if fix {
            let mut result = self.doctor_fix_result.lock().expect("lock");
            if let Some(result) = result.take() {
                return result;
            }
        }
        macc_core::engine::Engine::project_run_doctor(&self.inner, paths, fix, interaction)
    }
}

fn doctor_check(
    name: &str,
    tool_id: Option<&str>,
    target: &str,
    kind: DoctorCheckKind,
    severity: CheckSeverity,
    status: ToolStatus,
) -> ToolCheck {
    ToolCheck {
        name: name.to_string(),
        tool_id: tool_id.map(ToString::to_string),
        check_target: target.to_string(),
        kind,
        status,
        severity,
        fix_hint: None,
    }
}

fn coordinator_event(seq: i64, event_id: &str, event_type: &str) -> CoordinatorEvent {
    CoordinatorEvent {
        event_id: Some(event_id.to_string()),
        run_id: Some("run-1".to_string()),
        seq,
        event_type: event_type.to_string(),
        task_id: Some("WEB-BACKEND-008".to_string()),
        phase: Some("implement".to_string()),
        status: Some("ok".to_string()),
        ts: Some("2026-03-19T12:00:00Z".to_string()),
        message: None,
        raw: serde_json::json!({
            "schema_version": COORDINATOR_EVENT_SCHEMA_VERSION,
            "event_id": event_id,
            "run_id": "run-1",
            "seq": seq,
            "ts": "2026-03-19T12:00:00Z",
            "source": "coordinator",
            "task_id": "WEB-BACKEND-008",
            "type": event_type,
            "phase": "implement",
            "status": "ok",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::web::build_web_router;
    use crate::commands::web::errors;
    use crate::commands::web::terminal;
    use axum::body::Body;
    use axum::extract::Request;
    use http_body_util::BodyExt;
    use macc_core::config::WebAssetsMode;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tower::ServiceExt;

    include!("tests_body.inc");
}
