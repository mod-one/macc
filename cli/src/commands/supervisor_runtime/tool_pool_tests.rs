use super::*;
use macc_core::coordinator::rate_limit::ToolThrottleState;

/// A project with two usable tools: `primary` (the supervisor's) and `backup`.
fn project() -> (
    tempfile::TempDir,
    ProjectPaths,
    CanonicalConfig,
    SupervisorConfig,
) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join(".macc/tools.d")).unwrap();
    for id in ["primary", "backup"] {
        std::fs::write(
            root.join(format!(".macc/tools.d/{id}.tool.yaml")),
            serde_json::json!({
                "api_version":"v1","id":id,"display_name":id,"fields":[],
                "performer":{"command":"true","runner":"unused","args":[],"prompt":{"mode":"stdin"}}
            })
            .to_string(),
        )
        .unwrap();
    }
    let mut canonical = CanonicalConfig::default();
    canonical.tools.enabled = vec!["backup".into(), "primary".into()];
    let config = SupervisorConfig {
        tool: Some("primary".into()),
        model: Some("primary-model".into()),
        ..Default::default()
    };
    let paths = ProjectPaths::from_root(root);
    (tmp, paths, canonical, config)
}

fn throttle(paths: &ProjectPaths, tool: &str, until: u64) {
    SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(paths))
        .upsert_tool_throttle(
            tool,
            &ToolThrottleState {
                tool_id: tool.into(),
                throttled_until: until,
                ..Default::default()
            },
        )
        .unwrap();
}

fn now() -> u64 {
    chrono::Utc::now().timestamp() as u64
}

#[test]
fn the_configured_tool_comes_first_and_fallbacks_use_their_own_settings() {
    let (_tmp, paths, canonical, config) = project();
    assert_eq!(
        Agent::candidates(&canonical, &config),
        vec!["primary", "backup"]
    );
    let primary = Agent::resolve_as(&paths.root, &canonical, &config, "primary").unwrap();
    assert_eq!(primary.model, "primary-model");
    let backup = Agent::resolve_as(&paths.root, &canonical, &config, "backup").unwrap();
    assert_eq!(
        backup.model, "",
        "the primary tool's model is not passed to a fallback"
    );
}

#[test]
fn a_tool_at_its_usage_limit_falls_back_to_the_next_enabled_tool() {
    let (_tmp, paths, canonical, config) = project();
    let Selection::Available(agent) = select(&paths, &canonical, &config).unwrap() else {
        panic!("primary is available");
    };
    assert_eq!(agent.id, "primary");

    throttle(&paths, "primary", now() + 3600);
    let Selection::Available(agent) = select(&paths, &canonical, &config).unwrap() else {
        panic!("backup is available");
    };
    assert_eq!(agent.id, "backup");
    assert!(!available(
        &paths,
        &Agent::resolve(&paths.root, &canonical, &config).unwrap()
    )
    .unwrap());
}

#[test]
fn with_every_tool_cooling_down_the_supervisor_reports_when_one_is_back() {
    let (_tmp, paths, canonical, config) = project();
    let soon = now() + 1800;
    throttle(&paths, "primary", now() + 7200);
    throttle(&paths, "backup", soon);
    let selection = select(&paths, &canonical, &config).unwrap();
    let Selection::Unavailable { until, ref tools } = selection else {
        panic!("no tool is available");
    };
    assert_eq!(until, soon, "the earliest tool decides the retry");
    assert_eq!(tools.len(), 2);
    let message = selection.message().unwrap();
    assert!(
        message.starts_with("No supervisor tool available"),
        "{message}"
    );
    assert!(message.contains("nothing was escalated"), "{message}");
    assert!(message.contains(&stamp(soon)), "{message}");
}

#[test]
fn a_quota_failure_becomes_a_wait_never_an_escalation() {
    let (tmp, paths, canonical, config) = project();
    let dir = tmp.path().join(".macc/log/supervisor/incident-attempt-1");
    std::fs::create_dir_all(&dir).unwrap();
    let quota =
        serde_json::json!({"provider":"primary","error_code":"E602","retry_after_seconds":600});
    std::fs::write(dir.join("tool-error.json"), quota.to_string()).unwrap();

    // The primary tool ran out mid-intervention: retry now with the backup.
    let wait = absorb_quota_failure(
        &paths,
        &canonical,
        &config,
        "primary",
        "primary-model",
        &dir,
    )
    .unwrap()
    .expect("a quota failure is absorbed");
    assert!(wait.contains("primary hit its usage limit"), "{wait}");
    assert!(wait.contains("retries now with backup"), "{wait}");
    assert!(recorded_wait(&dir).unwrap() <= now());

    // The backup ran out too: wait until the earliest is back.
    std::fs::write(
        dir.join("tool-error.json"),
        serde_json::json!({"provider":"backup","error_code":"E602","retry_after_seconds":900})
            .to_string(),
    )
    .unwrap();
    let wait = absorb_quota_failure(&paths, &canonical, &config, "backup", "", &dir)
        .unwrap()
        .unwrap();
    assert!(wait.contains("No supervisor tool available"), "{wait}");
    let until = recorded_wait(&dir).unwrap();
    assert!(
        until >= now() + 500 && until <= now() + 700,
        "primary is back first: {until}"
    );

    // Any other failure is not absorbed.
    std::fs::write(
        dir.join("tool-error.json"),
        serde_json::json!({"provider":"backup","error_code":"E701"}).to_string(),
    )
    .unwrap();
    assert!(
        absorb_quota_failure(&paths, &canonical, &config, "backup", "", &dir)
            .unwrap()
            .is_none()
    );
}

#[test]
fn waiting_for_a_tool_does_not_spend_the_attempt_budget() {
    let mut pending = super::super::policy::Pending {
        status: WAITING_TOOL.into(),
        attempts: 99,
        next_check: Some(1_000),
        ..Default::default()
    };
    assert!(!super::super::policy::ready(
        std::path::Path::new("."),
        &mut pending,
        serde_json::Value::Null,
        999,
        3
    ));
    assert!(super::super::policy::ready(
        std::path::Path::new("."),
        &mut pending,
        serde_json::Value::Null,
        1_000,
        3
    ));
}

#[test]
fn config_check_uses_live_catalog_and_reports_unavailable_model() {
    let (_tmp, paths, canonical, mut config) = project();
    let spec = paths.root.join(".macc/tools.d/primary.tool.yaml");
    let mut definition: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&spec).unwrap()).unwrap();
    definition["performer"]["preparation"] = serde_json::json!({
        "verify":{"command":"sh","args":["-c","echo 'available-1   Available (Low)'"]},
        "model_catalog":"id_and_label"
    });
    std::fs::write(spec, definition.to_string()).unwrap();
    let check =
        |config: &SupervisorConfig| super::super::check_tool(&paths.root, &canonical, config);
    let error = check(&config).unwrap_err().to_string();
    assert!(
        error.contains("primary-model") && error.contains("unavailable"),
        "{error}"
    );
    config.model = Some("Available (Low)".into());
    assert!(check(&config)
        .unwrap()
        .contains("account and model verified"));
}

#[test]
fn zero_capacity_excludes_implicit_fallbacks_but_preserves_fixed_roles() {
    let (_temp, _, mut canonical, config) = project();
    let limits = &mut canonical
        .automation
        .coordinator
        .get_or_insert_with(Default::default)
        .max_parallel_per_tool;
    limits.insert("backup".into(), 0);
    limits.insert("primary".into(), 0);
    assert_eq!(Agent::candidates(&canonical, &config), ["primary"]);
    canonical
        .automation
        .coordinator
        .as_mut()
        .unwrap()
        .coordinator_tool = Some("backup".into());
    assert_eq!(
        Agent::candidates(&canonical, &config),
        ["primary", "backup"]
    );
}
