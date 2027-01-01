use super::*;
use crate::workspace_tests::{export_buffer, fixture, render, text};
use macc_core::coordinator::{
    view_model::{LiveTaskRow, TaskHealth, TaskPhase},
    RuntimeStatus, WorkflowState,
};

fn state_with_worker_and_intervention() -> (tempfile::TempDir, AppState) {
    let (project, mut s) = fixture();
    navigation::Destination::Live.open(&mut s);
    s.coordinator_ownership.is_owner = true;
    s.coordinator_ownership.record = Some(serde_json::from_value(serde_json::json!({
        "process": {"kind":"Project","project_root":project.path(),"pid":null},
        "owner":{"kind":"Tui","client_id":"tui-preview","connected_at":""},"viewers":[],"started_at":""
    })).unwrap());
    s.observations.latest = Some(observations::Snapshot {
        readiness: macc_core::onboarding::ReadinessLadder { steps: vec![], blocking_count: 0 },
        trust: None, supervisor_status: Some("Supervisor waiting · intervention escalated".into()),
        intervention: Some(serde_json::from_value(serde_json::json!({
            "running":true,"active":false,"status":"escalated","attempt":2,"incident_id":"incident-42",
            "started_at": (chrono::Utc::now()-chrono::Duration::minutes(24)).to_rfc3339(),
            "phase_started_at": (chrono::Utc::now()-chrono::Duration::minutes(3)).to_rfc3339(),
            "task_ids":["BOOT-VERIFY"], "tool":"test-cli","reason":"Windows desktop verification requires an interactive runner.",
            "next_action":"Attach the Windows runner report.", "target_branch":"main","findings":[]
        })).unwrap()),
        prd: "bootstrap.json".into(),
    });
    s.coordinator_snapshot = Some(state::CoordinatorTaskSnapshot {
        pending_files: Default::default(),
        total: 2,
        todo: 0,
        active: 1,
        blocked: 1,
        merged: 0,
        approved: 0,
        throttled_tools: vec![],
        task_rows: vec![LiveTaskRow {
            health: TaskHealth::Healthy,
            worker_id: "worker-01".into(),
            task_id: "BOOT-DOC".into(),
            workflow_state: WorkflowState::InProgress,
            runtime_status: RuntimeStatus::Running,
            phase: TaskPhase::Testing,
            tool: "test-cli".into(),
            model: "test-model".into(),
            effort: "high".into(),
            age: Duration::from_secs(80),
            phase_age: None,
            heartbeat_age: Some(Duration::from_secs(3)),
            last_event_age: None,
            current_message: Some("Running documentation checks".into()),
            worktree: Some(".macc/worktree/worker-01".into()),
            branch: Some("docs/bootstrap".into()),
            last_error_code: None,
            last_error: None,
            result_explanation: None,
        }],
    });
    s.coordinator_run_summary = Some(serde_json::from_value(serde_json::json!({
        "run_id":"previous","status":"blocked","severity":"error","headline":"BOOT-VERIFY is waiting for desktop verification.",
        "cause":"The retained task requires a Windows runner.","task_id":"BOOT-VERIFY","occurred_at": chrono::Utc::now().to_rfc3339(),
        "next_action":"Review the verification request in Inbox.","dependent_task_ids":[],"repeated_count":1,"recent_runs":[]
    })).unwrap());
    (project, s)
}

#[test]
fn paused_provider_error_uses_the_matching_diagnosis() {
    let (_project, mut state) = state_with_worker_and_intervention();
    state.coordinator_pause_error = Some("E901 missing explanation".into());
    state.coordinator_pause_task_id = Some("BOOT-DOC".into());
    state.coordinator_pause_summary =
        Some(macc_core::service::run_summary::CoordinatorRunSummary {
            task_id: Some("BOOT-DOC".into()),
            error_code: Some("E201".into()),
            cause: "Login expired. Renew the session.".into(),
            ..Default::default()
        });
    let screen = text(&render(&state, 160, 44));
    assert!(
        screen.contains("Login expired. Renew the session."),
        "{screen}"
    );
    assert!(!screen.contains("E901 missing explanation"));
}

#[test]
fn live_response_row_is_pinned_without_inflating_task_counts() {
    let (_project, mut state) = state_with_worker_and_intervention();
    let live = state
        .observations
        .latest
        .as_mut()
        .unwrap()
        .intervention
        .as_mut()
        .unwrap();
    live.kind = macc_core::supervisor::live::SupervisorWorkKind::Response;
    live.job_id = Some("response-42".into());
    live.status = "resume_needs_review".into();
    live.activity = Some("Plan effects applied; worker restart blocked".into());
    handle_key(&mut state, KeyCode::Up);
    let screen = text(&render(&state, 180, 48));
    assert!(
        screen.contains("LIVE TASKS · supervisor response"),
        "{screen}"
    );
    assert!(screen.contains("response BOOT-VERIFY"), "{screen}");
    assert!(
        screen.contains("Plan effects applied; worker restart blocked"),
        "{screen}"
    );
    assert!(screen.contains("tasks 2 · todo 0"), "{screen}");
    assert!(state.selected_live_task().is_none());
}

#[test]
fn live_breakdown_uses_shared_backend_attribution() {
    let (project, mut state) = state_with_worker_and_intervention();
    macc_core::coordinator::state::coordinator_state_registry_save(
        project.path(),
        &Default::default(),
        &serde_json::json!({"tasks":[
            {"id":"ROOT", "state":"blocked", "task_runtime":{"last_error_code":"E903"}},
            {"id":"CHILD", "state":"blocked", "task_runtime":{"last_error_code":"E905"}},
            {"id":"EXTERNAL", "state":"blocked", "task_runtime":{"last_error_code":"E904"}},
            {"id":"BOOT-DOC", "state":"in_progress"}
        ]}),
    )
    .unwrap();
    state.coordinator_snapshot.as_mut().unwrap().blocked = 3;
    state.coordinator_snapshot.as_mut().unwrap().total = 4;
    let screen = text(&render(&state, 180, 48));
    assert!(
        screen.contains("1 root block(s), 1 external wait(s), 1 dependent task(s)"),
        "{screen}"
    );
    assert!(screen.contains("blocked 3"), "{screen}");
}

#[test]
fn supervisor_diagnosis_stays_visible_in_last_result_after_closing_the_popup() {
    let (_project, mut state) = state_with_worker_and_intervention();
    let summary = state.coordinator_run_summary.as_mut().unwrap();
    summary.supervisor = Some(
        serde_json::from_value(serde_json::json!({
            "status":"escalated", "diagnosis":"Worker provenance check failed.",
            "outcome":"Original PRD preserved.", "next_action":"Inspect the file."
        }))
        .unwrap(),
    );
    let screen = text(&render(&state, 150, 46));
    let result = screen.split("LAST RESULT").nth(1).unwrap();
    assert!(result.contains("Worker provenance check failed."));
    assert!(result.contains("Original PRD preserved."));
}
#[test]
fn live_preserves_field_order_and_stacks_full_width_panes() {
    let (_project, mut s) = state_with_worker_and_intervention();
    for (width, height) in [(80, 24), (120, 36), (180, 48)] {
        let buffer = render(&s, width, height);
        let screen = text(&buffer);
        let lines: Vec<_> = screen.lines().collect();
        let position = |title: &str| {
            lines
                .iter()
                .enumerate()
                .find_map(|(i, l)| l.find(title).map(|x| (i, l[..x].chars().count())))
                .unwrap()
        };
        let (list, x) = position("LIVE TASKS");
        let (detail, dx) = position("SELECTED TASK DETAIL");
        let (result, rx) = position("LAST RESULT");
        assert!(list < detail && detail < result);
        assert_eq!((x, x), (dx, rx));
        let headings: Vec<_> = lines[list + 1].split_whitespace().collect();
        let header = headings.join(" ");
        assert!(
            header.contains("Health Worker Task ID Status Tool Model Effort Age Phase HB"),
            "{screen}"
        );
        assert!(buffer.content.iter().any(|c| c.symbol() == "●"
            && c.fg == theme().good
            && c.bg == theme().operate_selection));
        export_buffer("live-worker", &s, width, height);
    }
    handle_key(&mut s, KeyCode::Char('l'));
    let screen = text(&render(&s, 120, 36));
    assert!(!screen.contains("LAST RESULT"));
    assert!(screen.contains("SELECTED TASK DETAIL"));
}

#[test]
fn supervisor_selection_changes_detail_and_disables_worker_commands() {
    let (_project, mut s) = state_with_worker_and_intervention();
    handle_key(&mut s, KeyCode::Up);
    assert!(s.selected_live_task().is_none());
    let buffer = render(&s, 120, 36);
    assert!(text(&buffer).contains("SUPERVISOR TASK DETAIL"));
    assert!(text(&buffer).contains("Windows desktop verification"));
    assert!(buffer
        .content
        .iter()
        .any(|c| c.symbol() == "▲" && c.fg == theme().warn && c.bg == theme().operate_selection));
    use command_catalog::Action as A;
    let commands = command_catalog::active(&s);
    for action in [A::StopTask, A::RetryTask, A::Diff] {
        assert!(commands.iter().any(|c| c.action == action && !c.enabled));
    }
    assert!(commands
        .iter()
        .any(|c| c.key == Some(KeyCode::Enter) && c.action == A::SupervisorReport && c.enabled));
    export_buffer("live-supervisor", &s, 120, 36);
    let compact = text(&render(&s, 48, 40));
    for label in [
        "Health", "Worker", "Task ID", "Status", "Tool", "Model", "Effort", "Age", "Phase", "HB",
    ] {
        assert!(compact.contains(label), "{compact}");
    }
    handle_key(&mut s, KeyCode::Down);
    assert_eq!(s.selected_live_task().unwrap().task_id, "BOOT-DOC");
    assert!(text(&render(&s, 120, 36)).contains("SELECTED TASK DETAIL"));
    s.coordinator_snapshot.as_mut().unwrap().task_rows.clear();
    assert!(text(&render(&s, 120, 36)).contains("SUPERVISOR TASK DETAIL"));
    s.observations.latest.as_mut().unwrap().intervention = None;
    assert!(text(&render(&s, 120, 36)).contains("SELECTED TASK DETAIL"));
}

#[test]
fn stopped_run_is_visible_until_work_resumes_or_the_queue_is_resolved() {
    let (_project, mut state) = state_with_worker_and_intervention();
    state.coordinator_snapshot.as_mut().unwrap().active = 0;
    let screen = text(&render(&state, 160, 44));
    assert!(screen.contains("Stopped · blocked"));
    assert!(next_step_text(&state, 150).contains("BOOT-VERIFY"));
    state.coordinator_snapshot.as_mut().unwrap().blocked = 0;
    assert!(state.unresolved_run().is_none());
}

#[test]
fn blocked_check_is_selectable_without_counting_as_active_or_enabling_retry() {
    let (project, mut s) = fixture();
    navigation::Destination::Live.open(&mut s);
    let registry = serde_json::json!({"tasks":[{"id":"CHECKED","state":"blocked","task_runtime":{"resume_check":{
        "id":"example","category":"technical_condition","phase":"test","criterion":"Report for this commit",
        "last":{"status":"waiting","detail":"Publish staging report"},"checked_at":"2026-01-01T00:00:00Z"
    }}}]});
    macc_core::coordinator::state::coordinator_state_registry_save(
        project.path(),
        &Default::default(),
        &registry,
    )
    .unwrap();
    s.refresh_coordinator_snapshot();
    let snapshot = s.coordinator_snapshot.as_ref().unwrap();
    assert_eq!((snapshot.active, snapshot.blocked), (0, 1));
    assert_eq!(s.selected_live_task().unwrap().task_id, "CHECKED");
    assert!(text(&render(&s, 140, 40)).contains("Publish staging report"));
    let commands = command_catalog::active(&s);
    assert!(commands
        .iter()
        .any(|c| c.action == command_catalog::Action::RetryTask && !c.enabled));
}

#[test]
fn live_detail_shows_every_prerequisite_including_pending_human_approval() {
    let (project, mut state) = fixture();
    navigation::Destination::Live.open(&mut state);
    let registry = serde_json::json!({"tasks":[{"id":"CHECKED","state":"blocked","task_runtime":{"resume_checks":[
        {"id":"ci","category":"technical_condition","phase":"test","criterion":"CI report",
         "last":{"status":"ready","detail":"CI report verified"},"checked_at":"2026-01-01T00:00:00Z"},
        {"id":"approval","category":"human_approval","phase":"test","criterion":"Release owner approval",
         "last":null,"checked_at":null}
    ]}}]});
    macc_core::coordinator::state::coordinator_state_registry_save(
        project.path(),
        &Default::default(),
        &registry,
    )
    .unwrap();
    state.refresh_coordinator_snapshot();
    let screen = text(&render(&state, 140, 40));
    assert!(screen.contains("CI report verified"));
    assert!(screen.contains("Release owner approval"));
    assert!(screen.contains("resolve human · verify quorum"));
    assert!(screen.contains("resolve external · verify automatic"));
    assert_eq!(state.coordinator_snapshot.as_ref().unwrap().blocked, 1);
}

#[test]
fn retained_lock_names_owner_without_offering_a_phase_retry() {
    let (project, mut state) = fixture();
    navigation::Destination::Live.open(&mut state);
    let registry = serde_json::json!({
        "tasks":[{"id":"WEB","state":"todo","exclusive_resources":["lab"]}],
        "queue_resource_reservations":{"lab":"NATIVE"},
        "resource_locks":{"lab":{"task_id":"retained-prd:NATIVE","claim_id":"retained-prd"}}
    });
    macc_core::coordinator::state::coordinator_state_registry_save(
        project.path(),
        &Default::default(),
        &registry,
    )
    .unwrap();
    state.refresh_coordinator_snapshot();
    let screen = text(&render(&state, 140, 40));
    assert!(screen.contains("WEB waits for lab (retained PRD, task NATIVE)"));
    state.coordinator_pause_error = Some("MACC-PRD-RESOURCE-WAIT WEB awaits lab".into());
    assert!(text(&render(&state, 140, 40)).contains("PRD queue waiting for resources"));
    for key in [KeyCode::Char('r'), KeyCode::Char('s'), KeyCode::Enter] {
        assert!(command_catalog::resolve(&state, key, false).is_none());
    }
}

#[test]
fn active_supervisor_remains_visible_without_workers() {
    let (_project, mut state) = state_with_worker_and_intervention();
    let tasks = state.coordinator_snapshot.as_mut().unwrap();
    tasks.task_rows.clear();
    tasks.active = 0;
    let live = state
        .observations
        .latest
        .as_mut()
        .unwrap()
        .intervention
        .as_mut()
        .unwrap();
    live.active = true;
    live.status = "processing".into();
    live.kind = macc_core::supervisor::live::SupervisorWorkKind::Response;
    let screen = text(&render(&state, 180, 48));
    for label in ["supervisor active", "active 0", "response BOOT-VERIFY"] {
        assert!(screen.contains(label), "{label} missing in {screen}");
    }
}

#[test]
fn retained_worker_displays_uncommitted_work_separately() {
    let (_project, mut s) = state_with_worker_and_intervention();
    let snap = s.coordinator_snapshot.as_mut().unwrap();
    snap.task_rows[0].workflow_state = WorkflowState::Blocked;
    snap.pending_files.insert(
        "BOOT-DOC".into(),
        (
            "worker-01".into(),
            std::time::Instant::now(),
            "29 tracked · 621 untracked".into(),
        ),
    );
    let screen = text(&render(&s, 150, 44));
    assert!(
        screen.contains("Uncommitted") && screen.contains("29 tracked · 621 untracked"),
        "{screen}"
    );
}

#[test]
fn current_escalation_is_visible_before_long_initial_diagnosis() {
    let (_project, mut state) = state_with_worker_and_intervention();
    state.coordinator_pause_error = Some("initial generic failure".into());
    let mut pause = state.coordinator_run_summary.clone().unwrap();
    pause.supervisor = Some(
        serde_json::from_value(serde_json::json!({
            "status":"escalated","diagnosis":"original details ".repeat(120),
            "outcome":"Conflicting paths in source.txt","next_action":"Inspect the recovery refs."
        }))
        .unwrap(),
    );
    state.coordinator_pause_summary = Some(pause);
    let screen = text(&render(&state, 110, 32));
    assert!(
        screen.contains("Conflicting paths in source.txt")
            && screen.contains("Inspect the recovery refs."),
        "{screen}"
    );
}

fn with_stop_response(
    state: &mut AppState,
    impact: macc_core::coordinator::decisions::ResumeImpact,
) {
    let summary = state.coordinator_run_summary.as_mut().unwrap();
    summary.plan_id = Some("plan-a".into());
    summary.epoch = 4;
    summary.resume_blocker = Some(macc_core::coordinator::decisions::ResumeBlocker {
        job_id: "job-a".into(),
        plan_id: "plan-a".into(),
        run_id: "previous".into(),
        epoch: 4,
        task_id: "BOOT-VERIFY".into(),
        impact,
        reason: "BOOT-VERIFY checkpoint context changed".into(),
        needs_review: false,
    });
}

#[test]
fn current_resume_failure_precedes_original_stop_and_replaces_stale_advice() {
    let (_project, mut state) = state_with_worker_and_intervention();
    with_stop_response(
        &mut state,
        macc_core::coordinator::decisions::ResumeImpact::Coordinator,
    );
    let live = state
        .observations
        .latest
        .as_mut()
        .unwrap()
        .intervention
        .as_mut()
        .unwrap();
    live.kind = macc_core::supervisor::live::SupervisorWorkKind::Response;
    live.plan_id = Some("other-plan".into());
    live.status = "analyzing".into();
    live.active = true;
    live.reason = Some("Separate response".into());
    state.coordinator_run_summary.as_mut().unwrap().supervisor = Some(
        serde_json::from_value(serde_json::json!({
            "status":"escalated", "diagnosis":"Old escalation", "next_action":"Ask the owner again"
        }))
        .unwrap(),
    );
    let screen = text(&render(&state, 180, 55));
    let result = screen.split("LAST RESULT").nth(1).unwrap();
    assert!(
        result.find("checkpoint context changed").unwrap()
            < result.find("Original coordinator stop").unwrap()
    );
    assert!(
        result.contains("Inspect response in Inbox")
            && !result.contains("Separate response")
            && result.contains("requires a Windows runner"),
        "{result}"
    );
    assert!(
        !result.contains("Ask the owner again")
            && !result.contains("Review the verification request")
    );
}

#[test]
fn another_resume_cannot_replace_the_selected_run_advice() {
    let (_project, mut s) = state_with_worker_and_intervention();
    for (run, task) in [("other", "BOOT-VERIFY"), ("previous", "OTHER")] {
        let live = s
            .observations
            .latest
            .as_mut()
            .unwrap()
            .intervention
            .as_mut()
            .unwrap();
        live.kind = macc_core::supervisor::live::SupervisorWorkKind::Response;
        live.resume_run_id = Some(run.into());
        live.task_ids = vec![task.into()];
        live.status = "resume_blocked".into();
        let screen = text(&render(&s, 150, 45));
        assert!(!screen.contains("LAST RESULT ·"));
        assert!(screen.contains("Review the verification request"));
    }
}

#[test]
fn resume_scope_and_action_fit_small_terminals() {
    use macc_core::coordinator::decisions::ResumeImpact::*;
    let (_project, mut s) = state_with_worker_and_intervention();
    for (impact, label) in [
        (Worker, "Worker only"),
        (Coordinator, "Coordinator start blocked"),
    ] {
        with_stop_response(&mut s, impact);
        for (width, height) in [(80, 24), (100, 30), (120, 36)] {
            let screen = text(&render(&s, width, height));
            assert!(
                screen.contains(label) && screen.contains("Inspect response in Inbox"),
                "{screen}"
            );
        }
        s.coordinator_run_summary
            .as_mut()
            .unwrap()
            .resume_blocker
            .as_mut()
            .unwrap()
            .needs_review = true;
        for (width, height) in [(80, 24), (180, 55)] {
            let screen = text(&render(&s, width, height));
            assert!(
                screen.contains(label) && screen.contains("[I] Inbox > [4] Reviews > Enter"),
                "{screen}"
            );
        }
    }
}

#[test]
fn mismatched_stop_scope_preserves_advice() {
    let (_project, mut s) = state_with_worker_and_intervention();
    for mismatch in ["plan", "task", "run", "epoch", "unknown"] {
        with_stop_response(
            &mut s,
            macc_core::coordinator::decisions::ResumeImpact::Worker,
        );
        let summary = s.coordinator_run_summary.as_mut().unwrap();
        match mismatch {
            "plan" => summary.plan_id = Some("other".into()),
            "task" => summary.task_id = Some("other".into()),
            "run" => summary.run_id = "other".into(),
            "epoch" => summary.epoch += 1,
            _ => summary.plan_id = None,
        }
        let screen = text(&render(&s, 150, 45));
        assert!(
            screen.contains("Review the verification request")
                && !screen.contains("Inspect response in Inbox"),
            "{screen}"
        );
    }
}

#[test]
fn unlinked_response_has_its_own_details_without_replacing_stop_advice() {
    use macc_core::coordinator::decisions::{ResumeImpact, UnlinkedResume};
    let (_project, mut state) = state_with_worker_and_intervention();
    let notice = UnlinkedResume {
        job_id: "job-from-old-version".into(),
        task_id: "BOOT-VERIFY".into(),
        plan_id: "plan-a".into(),
        status: "blocked".into(),
        impact: ResumeImpact::Coordinator,
        reason: "source_hashes changed".into(),
        checked_at: Some("2026-12-28T13:43:27Z".into()),
        checkpoint_id: Some("original-checkpoint".into()),
    };
    let summary = state.coordinator_run_summary.as_mut().unwrap();
    summary.plan_id = Some("plan-a".into());
    summary.unlinked_responses = vec![
        UnlinkedResume {
            plan_id: "other-plan".into(),
            reason: "foreign plan".into(),
            ..notice.clone()
        },
        UnlinkedResume {
            task_id: "BOOT-DOC".into(),
            reason: "foreign task".into(),
            ..notice.clone()
        },
        notice,
    ];
    for (width, height) in [(80, 24), (180, 55)] {
        let screen = text(&render(&state, width, height));
        let result = screen.split("LAST RESULT").nth(1).unwrap();
        assert!(
            result.contains("[b] Unlinked response · Coordinator start blocked"),
            "{screen}"
        );
        if height > 24 {
            assert!(
                result.contains("source_hashes changed")
                    && result.contains("historical advice")
                    && result.contains("Review the verification request"),
                "{result}"
            );
        }
        crate::handle_key(&mut state, KeyCode::Char('b'));
        let detail = state.coordinator_task_explain_popup.as_deref().unwrap();
        assert!(
            detail.contains("job-from-old-version")
                && detail.contains("original-checkpoint")
                && detail.contains("source_hashes changed")
                && !detail.contains("foreign"),
            "{detail}"
        );
        assert!(text(&render(&state, width, height)).contains("No recorded origin"));
        crate::handle_key(&mut state, KeyCode::Esc);
        assert!(state.coordinator_task_explain_popup.is_none());
    }
    with_stop_response(&mut state, ResumeImpact::Worker);
    let screen = text(&render(&state, 180, 55));
    assert!(
        screen.contains("LAST RESULT · Worker only")
            && screen.contains("[b] Unlinked response")
            && screen.contains("checkpoint context changed")
            && !screen.contains("Review the verification request"),
        "{screen}"
    );
    state.coordinator_run_summary.as_mut().unwrap().plan_id = None;
    assert!(!text(&render(&state, 180, 55)).contains("Unlinked response"));
    crate::handle_key(&mut state, KeyCode::Char('b'));
    assert!(state.coordinator_task_explain_popup.is_none());
}

#[test]
fn retained_fix_popup_distinguishes_worker_block_from_supervisor_refusal() {
    let (_project, mut state) = state_with_worker_and_intervention();
    state.coordinator_pause_error = Some("unblock-task --evidence".into());
    let mut pause = state.coordinator_run_summary.clone().unwrap();
    pause.error_code = Some("E903".into());
    pause.cause = "Missing historical response".into();
    pause.supervisor = Some(serde_json::from_value(serde_json::json!({
        "status":"escalated", "diagnosis":"Initial investigation",
        "outcome":"Validation failed in worker copy", "next_action":"Inspect the validation log."
    })).unwrap());
    state.coordinator_pause_summary = Some(pause);
    let screen = text(&render(&state, 120, 40));
    assert!(
        screen.contains("Missing historical response")
            && screen.contains("Validation failed in worker copy")
            && screen.contains("Inspect the validation log."),
        "{screen}"
    );
    assert!(!screen.contains("unblock-task --evidence"));
}
