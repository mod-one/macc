//! Real native versions, leases and late answers; no provider or network.
use super::tests::fixture as base_fixture;
use super::*;
use serde_json::json;
use std::collections::BTreeMap;
fn fixture() -> (
    tempfile::TempDir,
    Store,
    Plan,
    crate::coordinator::model::TaskRegistry,
    Policy,
) {
    let (tmp, store, plan, registry, p) = base_fixture();
    std::fs::write(
        tmp.path().join("prd.json"),
        serde_json::to_vec(&plan.graph).unwrap(),
    )
    .unwrap();
    std::fs::write(tmp.path().join(".gitignore"), ".macc/\n").unwrap();
    for args in [
        vec!["add", "prd.json", ".gitignore"],
        vec!["commit", "-m", "Fixture requirements"],
    ] {
        assert!(std::process::Command::new("git")
            .current_dir(tmp.path())
            .args(args)
            .output()
            .unwrap()
            .status
            .success());
    }
    crate::coordinator::state::coordinator_state_registry_save(
        tmp.path(),
        &BTreeMap::new(),
        &registry.to_value().unwrap(),
    )
    .unwrap();
    (tmp, store, plan, registry, p)
}
fn request(key: &str) -> Request {
    serde_json::from_value(json!({"idempotency_key":key,"task_id":"A","kind":"intervention","question":"Provide isolated device access or defer observations?","context":"Hardware unavailable","recommendation":"Use isolated access when available","investigated":["Checked local access"],"risk":"high","impact":{"evidence":["No USB access"]},"intervention":{"action":"Connect isolated device","inaccessible_reason":"No USB access","expected_result":"adb get-state output","verification":"Independent adb probe"},"options":[{"id":"provide","label":"Provide device access","intervention_response":"completed"},{"id":"defer","label":"Keep observations unverified","intervention_response":"defer_observation"}],"response_fields":[{"id":"device","label":"Device output","required":true}]})).unwrap()
}
#[test]
fn explicit_deferral_has_no_fabricated_action_and_does_not_establish_compliance() {
    let (tmp, mut store, plan, _, p) = fixture();
    let d = store
        .submit(&plan, request("defer"), "agent:A", "agent", &p)
        .unwrap();
    let mut answer = AnswerInput {
        response_mode: Some(AnswerMode::Structured),
        text: "Keep observations unverified".into(),
        option: Some("defer".into()),
        ..Default::default()
    };
    answer.fields.insert("performed".into(), "yes".into());
    assert!(store
        .answer_details(&d.id, d.version, &answer, "Human", &p)
        .is_err());
    answer.fields.clear();
    let resolved = store
        .answer_details(&d.id, d.version, &answer, "Human", &p)
        .unwrap();
    assert_eq!(resolved.version, 2);
    assert_eq!(
        resolved.resolution.as_ref().unwrap().answered_version,
        Some(1)
    );
    assert!(!resolved
        .resolution
        .as_ref()
        .unwrap()
        .fields
        .contains_key("performed"));
    let (context, _) = store
        .issue(
            &store.plan(&plan.id).unwrap(),
            "A",
            "review-defer",
            "review",
            tmp.path(),
            &p,
        )
        .unwrap();
    store
        .issued(&plan.id, "review-defer", "review", &context.render(), &p)
        .unwrap();
    let output = format!("MACC_DECISION_ACK: {}\n", context.context_digest);
    assert!(store
        .complete(&plan.id, "review-defer", "review", &output, &p)
        .unwrap_err()
        .to_string()
        .contains("DM_COMPLIANCE"));
    assert!(pending_for_task(tmp.path(), "A").unwrap().is_none());
    store.verify().unwrap();
}
#[test]
fn legacy_completion_still_requires_real_result_and_required_device_field() {
    let (_tmp, mut store, plan, _, p) = fixture();
    let d = store
        .submit(&plan, request("complete"), "agent:A", "agent", &p)
        .unwrap();
    let mut input = AnswerInput {
        response_mode: Some(AnswerMode::Structured),
        text: "yes".into(),
        option: Some("provide".into()),
        ..Default::default()
    };
    assert!(store.answer_details(&d.id, 1, &input, "Human", &p).is_err());
    input.fields.insert("performed".into(), "yes".into());
    input
        .fields
        .insert("result".into(), "adb: connected".into());
    assert!(store.answer_details(&d.id, 1, &input, "Human", &p).is_err());
    input.fields.insert("device".into(), "ABC-42".into());
    assert!(store.answer_details(&d.id, 1, &input, "Human", &p).is_ok());
}
#[test]
fn explicit_fact_mode_and_unknown_or_contradictory_modes_are_checked_natively() {
    let (_tmp, mut store, plan, _, p) = fixture();
    let d = store
        .submit(&plan, request("fact"), "agent:A", "agent", &p)
        .unwrap();
    let mut input = AnswerInput {
        response_mode: Some(AnswerMode::Structured),
        text: "Device exists; not connected".into(),
        fields: BTreeMap::from([
            (RESPONSE_MODE.into(), "confirm_fact".into()),
            ("device".into(), "Device exists".into()),
        ]),
        ..Default::default()
    };
    input.option = Some("provide".into());
    assert!(store.answer_details(&d.id, 1, &input, "Human", &p).is_err());
    input.option = None;
    input.fields.insert(RESPONSE_MODE.into(), "guess".into());
    assert!(store.answer_details(&d.id, 1, &input, "Human", &p).is_err());
    input
        .fields
        .insert(RESPONSE_MODE.into(), "confirm_fact".into());
    let answered = store.answer_details(&d.id, 1, &input, "Human", &p).unwrap();
    assert_eq!(
        answered.resolution.unwrap().fields[RESPONSE_MODE],
        "confirm_fact"
    );
}
#[test]
fn native_wait_receipt_is_lease_fenced_invocation_scoped_and_survives_late_answer() {
    use crate::session_store as ss;
    let (tmp, mut store, plan, mut registry, p) = fixture();
    let root = tmp.path();
    let preview = ss::migrate(root, false, None).unwrap();
    ss::migrate(root, true, Some(&preview.source_sha256)).unwrap();
    let identity = crate::coordinator::session_identity::identity(
        root,
        root,
        "A",
        "performer",
        "fake",
        &json!({"id":"fake","performer":{"command":"fake","session":{"enabled":true}}}),
        &crate::coordinator::session_identity::SessionRouting {
            tier: String::new(),
            mode: "auto".into(),
        },
    )
    .unwrap();
    let grant = ss::acquire(
        root,
        &ss::AcquireRequest {
            identity,
            request_id: uuid::Uuid::new_v4().to_string(),
            owner_pid: std::process::id() as i64,
            preferred_provider_id: None,
            generate_provider_id: false,
            checkpoint_id: None,
        },
    )
    .unwrap();
    let d = store
        .submit(&plan, request("late"), "agent:A", "agent", &p)
        .unwrap();
    let mut stale = grant.key.clone();
    stale.generation += 1;
    assert!(ss::decision_wait::heartbeat_state(root, &stale, "current").is_err());
    assert!(
        ss::decision_wait::waiting_for_invocation(root, "A", "current")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        ss::decision_wait::heartbeat_state(root, &grant.key, "current").unwrap()["status"],
        "waiting_decision"
    );
    let receipt = ss::decision_wait::waiting_for_invocation(root, "A", "current")
        .unwrap()
        .unwrap();
    assert_eq!(receipt.decision.unwrap().id, d.id);
    assert!(
        ss::decision_wait::waiting_for_invocation(root, "A", "stale")
            .unwrap()
            .is_none()
    );
    assert!(
        ss::decision_wait::waiting_for_invocation(root, "B", "current")
            .unwrap()
            .is_none()
    );
    let kept = root.join(".macc/worktree/retained");
    assert!(std::process::Command::new("git")
        .current_dir(root)
        .args(["worktree", "add", "-b", "retained-branch"])
        .arg(&kept)
        .arg("main")
        .output()
        .unwrap()
        .status
        .success());
    std::fs::write(kept.join("unfinished.txt"), "Preserve unfinished work").unwrap();
    let task = registry.find_task_mut("A").unwrap();
    task.state = "blocked".into();
    task.task_runtime.current_phase = Some("review".into());
    task.worktree = Some(
        serde_json::from_value(
            json!({"worktree_path":kept,"branch":"retained-branch","base_branch":"main"}),
        )
        .unwrap(),
    );
    assert!(refresh_waits(root, &mut registry).unwrap());
    assert_eq!(
        registry.find_task("A").unwrap().task_runtime.extra["decision_wait"],
        d.id
    );
    let answer = AnswerInput {
        response_mode: Some(AnswerMode::Structured),
        text: "Explicitly defer".into(),
        option: Some("defer".into()),
        ..Default::default()
    };
    store
        .answer_details(&d.id, 1, &answer, "Human", &p)
        .unwrap();
    assert!(
        ss::decision_wait::waiting_for_invocation(root, "A", "current")
            .unwrap()
            .is_some()
    );
    assert!(pending_for_task(root, "A").unwrap().is_none());
    sync(root, &root.join("prd.json"), &mut registry).unwrap();
    let task = registry.find_task("A").unwrap();
    assert_eq!(
        task.worktree
            .as_ref()
            .and_then(|w| w.worktree_path.as_deref()),
        kept.to_str()
    );
    assert_eq!(task.task_runtime.current_phase.as_deref(), Some("review"));
    assert!(!task.task_runtime.extra.contains_key("decision_wait"));
    assert_eq!(
        std::fs::read_to_string(kept.join("unfinished.txt")).unwrap(),
        "Preserve unfinished work"
    );
}
#[test]
fn optional_option_semantics_preserve_legacy_serialization() {
    let value = json!({"id":"a","label":"A","consequences":[],"proposed_patch":null,"requires_replan":false});
    let option: OptionChoice = serde_json::from_value(value).unwrap();
    assert!(serde_json::to_value(option)
        .unwrap()
        .get("intervention_response")
        .is_none());
}

#[test]
fn an_answer_before_the_next_heartbeat_records_a_native_context_refresh() {
    use crate::session_store as ss;
    let (tmp, mut store, plan, _, p) = fixture();
    let root = tmp.path();
    let preview = ss::migrate(root, false, None).unwrap();
    ss::migrate(root, true, Some(&preview.source_sha256)).unwrap();
    let identity = crate::coordinator::session_identity::identity(
        root,
        root,
        "A",
        "performer",
        "fake",
        &json!({"id":"fake","performer":{"command":"fake","session":{"enabled":true}}}),
        &crate::coordinator::session_identity::SessionRouting {
            tier: String::new(),
            mode: "auto".into(),
        },
    )
    .unwrap();
    let grant = ss::acquire(
        root,
        &ss::AcquireRequest {
            identity,
            request_id: uuid::Uuid::new_v4().to_string(),
            owner_pid: std::process::id() as i64,
            preferred_provider_id: None,
            generate_provider_id: false,
            checkpoint_id: None,
        },
    )
    .unwrap();
    let d = store
        .submit(&plan, request("quick-answer"), "agent:A", "agent", &p)
        .unwrap();
    store
        .answer_details(
            &d.id,
            1,
            &AnswerInput {
                response_mode: Some(AnswerMode::Structured),
                text: "Explicitly defer observations".into(),
                option: Some("defer".into()),
                ..Default::default()
            },
            "Human",
            &p,
        )
        .unwrap();
    let state = ss::decision_wait::heartbeat_state(root, &grant.key, "quick").unwrap();
    assert_eq!(state["status"], "waiting_decision");
    let receipt = ss::decision_wait::waiting_for_invocation(root, "A", "quick")
        .unwrap()
        .unwrap();
    assert!(receipt.decision.is_none());
    assert!(receipt.reason.starts_with("DM_STALE:"));
}

#[test]
fn review_receipt_accepts_real_ack_after_tool_fence_but_rejects_echo_and_wrong_digest() {
    let (tmp, mut store, plan, _, p) = fixture();
    for (attempt, answer, expected) in [
        ("real", "real", None),
        ("positive", "positive", None),
        ("quoted", "quoted", Some("DM_ACK_EXCLUDED")),
        ("wrong", "wrong", Some("DM_ACK_MISMATCH")),
        ("absent", "absent", Some("DM_ACK_ABSENT")),
    ] {
        let (context, _) = store
            .issue(&plan, "A", attempt, "review", tmp.path(), &p)
            .unwrap();
        store
            .issued(&plan.id, attempt, "review", &context.render(), &p)
            .unwrap();
        let ack = format!("MACC_DECISION_ACK: {}", context.context_digest);
        let output=match answer {
            "real"=>format!("exec\nspec excerpt\n```\ncodex\n{ack}\nMACC_DECISION_COMPLIANCE: {{}}\nREVIEW_VERDICT: CHANGES_REQUESTED\n"),
            "positive"=>format!("{ack}\nMACC_DECISION_COMPLIANCE: {{}}\nREVIEW_VERDICT: OK\n"),
            "quoted"=>format!("assistant\n```text\n{ack}\n```\n"),
            "wrong"=>"assistant\nMACC_DECISION_ACK: wrong\n".into(),
            _=>"assistant\nReview has no acknowledgement\n".into(),
        };
        let result = store.complete(&plan.id, attempt, "review", &output, &p);
        if let Some(expected) = expected {
            assert!(result.unwrap_err().to_string().contains(expected));
        } else {
            let receipt = result.unwrap();
            assert!(receipt.acknowledged);
            assert_eq!(
                receipt.completion_status,
                if answer == "positive" {
                    "accepted"
                } else {
                    "changes_requested"
                }
            );
            assert_eq!(
                crate::coordinator::runtime::parse_review_verdict(&output),
                Some(if answer == "positive" {
                    crate::coordinator::engine::ReviewVerdict::Ok
                } else {
                    crate::coordinator::engine::ReviewVerdict::ChangesRequested
                })
            );
        }
    }
}
/// Regression: a performer that files its own replan decision while running
/// (AND-AUTH-001, decision awaiting_effects) must be re-dispatched for the
/// planning-only attempt once it exits, not parked as "worktree attached, not
/// resumable: runtime=idle" with the run stalling on its dependents.
#[test]
fn self_filed_replan_rearms_retained_planning_handoff_after_the_filer_exits() {
    use crate::coordinator::{
        repair_handoff::RESUME_KEY,
        task_selector::{
            diagnose_unschedulable_tasks, select_next_ready_task_typed, TaskSelectorConfig,
        },
        RuntimeStatus, WorkflowState,
    };
    let (tmp, mut store, plan, mut registry, p) = fixture();
    let root = tmp.path();
    let kept = root.join(".macc/worktree/retained");
    assert!(std::process::Command::new("git")
        .current_dir(root)
        .args(["worktree", "add", "-b", "retained-branch"])
        .arg(&kept)
        .arg("main")
        .output()
        .unwrap()
        .status
        .success());
    std::fs::write(kept.join("unfinished.txt"), "Preserve unfinished work").unwrap();
    {
        let task = registry.find_task_mut("A").unwrap();
        task.state = "in_progress".into();
        task.tool = Some("fake".into());
        task.task_runtime.current_phase = Some("dev".into());
        task.task_runtime.pid = Some(std::process::id() as i64);
        task.worktree = Some(
            serde_json::from_value(
                json!({"worktree_path":kept,"branch":"retained-branch","base_branch":"main"}),
            )
            .unwrap(),
        );
    }
    // The running performer files the contract change it cannot apply itself;
    // the answer selects a replan, so the decision awaits its graph effects.
    let r: Request = serde_json::from_value(json!({"idempotency_key":"self-replan","topic":"self-replan","task_id":"A","question":"Should AC-02 accept unavailable provider feedback?","context":"Provider callbacks are postponed","investigated":["Probed both callback routes"],"recommendation":"Revise AC-02","risk":"high","impact":{"shared_contract":true,"evidence":["Callback routes return 404"]}})).unwrap();
    let d = store.submit(&plan, r, "agent:A", "agent", &p).unwrap();
    let answer = AnswerInput {
        response_mode: Some(AnswerMode::Structured),
        text: "Keep the buttons; postpone callback validation".into(),
        effects: AnswerEffects::Replan,
        ..Default::default()
    };
    let d = store
        .answer_details(&d.id, d.version, &answer, "Human", &p)
        .unwrap();
    assert_eq!(d.status, "awaiting_effects");

    // While the filer still runs it is only marked as the decision's planner.
    sync(root, &root.join("prd.json"), &mut registry).unwrap();
    let task = registry.find_task("A").unwrap();
    assert_eq!(task.task_runtime.extra["decision_planning"], d.id);
    assert!(!task.task_runtime.extra.contains_key(RESUME_KEY));

    // The filer exits (DM_STALE context refresh) and leaves an idle retained attempt.
    {
        let task = registry.find_task_mut("A").unwrap();
        task.task_runtime.pid = None;
        task.set_workflow_state(WorkflowState::Todo);
        task.task_runtime.set_status(RuntimeStatus::Idle);
    }
    for _ in 0..2 {
        // Repeated cycles stay idempotent and keep the handoff armed.
        sync(root, &root.join("prd.json"), &mut registry).unwrap();
        let task = registry.find_task("A").unwrap();
        assert_eq!(task.workflow_state(), Some(WorkflowState::Todo));
        assert!(
            task.task_runtime.extra.contains_key(RESUME_KEY),
            "planning handoff must be re-armed for the retained worktree"
        );
        assert!(task.is_awaiting_same_worktree_retry());
    }
    let config = TaskSelectorConfig {
        enabled_tools: vec!["fake".into()],
        default_tool: "fake".into(),
        default_base_branch: "main".into(),
        max_parallel: 1,
        ..Default::default()
    };
    assert!(!diagnose_unschedulable_tasks(&registry, &config)
        .iter()
        .any(|t| t.id == "A" && t.reason.contains("not resumable")));
    let selected = select_next_ready_task_typed(&registry, &config).unwrap();
    assert_eq!(selected.id, "A");
    assert_eq!(
        std::fs::read_to_string(kept.join("unfinished.txt")).unwrap(),
        "Preserve unfinished work"
    );

    // Dependents get an actionable explanation instead of an operator question.
    let wait = super::waiting::PendingDecision::for_task(&d, "B").reason();
    assert!(wait.starts_with("DM_PENDING:"));
    assert!(wait.contains("planning-only attempt of task A"));
    assert!(!wait.contains("awaits operator resolution"));
}

#[test]
fn conflicting_retained_planning_handoff_retries_only_when_its_inputs_change() {
    use crate::coordinator::{repair_handoff::RESUME_KEY, RuntimeStatus, WorkflowState};
    let (tmp, mut store, plan, mut registry, p) = fixture();
    let root = tmp.path();
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    std::fs::write(root.join("shared.txt"), "base\n").unwrap();
    git(root, &["add", "shared.txt"]);
    git(root, &["commit", "-m", "Shared file"]);
    let kept = root.join(".macc/worktree/retained");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "retained-branch",
            kept.to_str().unwrap(),
            "main",
        ],
    );
    // Retained, uncommitted work and a later reference change touch the same lines.
    std::fs::write(kept.join("shared.txt"), "worker\n").unwrap();
    std::fs::write(root.join("shared.txt"), "reference\n").unwrap();
    git(root, &["commit", "-am", "Sibling task merged"]);
    {
        let task = registry.find_task_mut("A").unwrap();
        task.state = "in_progress".into();
        task.tool = Some("fake".into());
        task.task_runtime.current_phase = Some("dev".into());
        task.task_runtime.pid = Some(std::process::id() as i64);
        task.worktree = Some(
            serde_json::from_value(
                json!({"worktree_path":kept,"branch":"retained-branch","base_branch":"main"}),
            )
            .unwrap(),
        );
    }
    let r: Request = serde_json::from_value(json!({"idempotency_key":"conflict-replan","topic":"conflict-replan","task_id":"A","question":"Should AC-02 accept unavailable provider feedback?","context":"Provider callbacks are postponed","investigated":["Probed both callback routes"],"recommendation":"Revise AC-02","risk":"high","impact":{"shared_contract":true,"evidence":["Callback routes return 404"]}})).unwrap();
    let d = store.submit(&plan, r, "agent:A", "agent", &p).unwrap();
    let answer = AnswerInput {
        response_mode: Some(AnswerMode::Structured),
        text: "Keep the buttons; postpone callback validation".into(),
        effects: AnswerEffects::Replan,
        ..Default::default()
    };
    store
        .answer_details(&d.id, d.version, &answer, "Human", &p)
        .unwrap();
    sync(root, &root.join("prd.json"), &mut registry).unwrap();
    {
        let task = registry.find_task_mut("A").unwrap();
        task.task_runtime.pid = None;
        task.set_workflow_state(WorkflowState::Todo);
        task.task_runtime.set_status(RuntimeStatus::Idle);
    }
    let recovery_refs = || {
        let out = std::process::Command::new("git")
            .current_dir(root)
            .args(["for-each-ref", "refs/macc/recovery"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).lines().count()
    };
    let conflict_events = || {
        std::fs::read_to_string(root.join(".macc/log/events.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("Repair conflicts with retained task"))
            .count()
    };

    sync(root, &root.join("prd.json"), &mut registry).unwrap();
    let task = registry.find_task("A").unwrap();
    assert_eq!(task.workflow_state(), Some(WorkflowState::Blocked));
    assert!(!task.task_runtime.extra.contains_key(RESUME_KEY));
    let (refs, events) = (recovery_refs(), conflict_events());
    assert!(refs >= 1, "the original work is backed up once");

    // Unchanged conflict: later refreshes must not retry the merge.
    for _ in 0..3 {
        sync(root, &root.join("prd.json"), &mut registry).unwrap();
    }
    let task = registry.find_task("A").unwrap();
    assert_eq!(task.workflow_state(), Some(WorkflowState::Blocked));
    assert_eq!(recovery_refs(), refs, "no new recovery ref per refresh");
    assert_eq!(conflict_events(), events, "no repeated task_blocked event");
    assert_eq!(
        std::fs::read_to_string(kept.join("shared.txt")).unwrap(),
        "worker\n"
    );

    // After an operator unblock the handoff is attempted again; the same
    // retained content reuses its backup instead of minting a new ref.
    registry
        .find_task_mut("A")
        .unwrap()
        .set_workflow_state(WorkflowState::Todo);
    for _ in 0..3 {
        sync(root, &root.join("prd.json"), &mut registry).unwrap();
    }
    assert_eq!(
        registry.find_task("A").unwrap().workflow_state(),
        Some(WorkflowState::Blocked)
    );
    assert_eq!(recovery_refs(), refs, "identical work reuses its backup");

    // Changed inputs (the operator edits the retained work) are retried
    // automatically, once, without an unblock.
    std::fs::write(kept.join("shared.txt"), "worker, revised\n").unwrap();
    for _ in 0..3 {
        sync(root, &root.join("prd.json"), &mut registry).unwrap();
    }
    assert_eq!(
        recovery_refs(),
        refs * 2,
        "one new backup for the new content"
    );
    // Resolving the conflict lets the next refresh re-arm the handoff.
    std::fs::write(kept.join("shared.txt"), "reference\n").unwrap();
    sync(root, &root.join("prd.json"), &mut registry).unwrap();
    let task = registry.find_task("A").unwrap();
    assert_eq!(task.workflow_state(), Some(WorkflowState::Todo));
    assert!(task.task_runtime.extra.contains_key(RESUME_KEY));
}

#[test]
fn instructions_route_to_the_decision_owner_and_replace_older_ones() {
    use crate::coordinator::WorkflowState;
    let (tmp, mut store, plan, mut registry, p) = fixture();
    let root = tmp.path();
    // A files a contract question; B waits on it (the AND-AUTH-001/VERIFY case).
    let r: Request = serde_json::from_value(json!({"idempotency_key":"owner-question","topic":"owner-question","task_id":"A","question":"Should AC-02 require provider proof?","context":"Callbacks postponed","investigated":["Probed callbacks"],"recommendation":"Revise AC-02","risk":"high","impact":{"shared_contract":true,"evidence":["404"]}})).unwrap();
    let d = store.submit(&plan, r, "agent:A", "agent", &p).unwrap();
    for (id, wait) in [("A", None), ("B", Some(d.id.clone()))] {
        let task = registry.find_task_mut(id).unwrap();
        task.set_workflow_state(WorkflowState::Blocked);
        if let Some(wait) = wait {
            task.task_runtime
                .extra
                .insert("decision_wait".into(), json!(wait));
        }
    }
    crate::coordinator::state::coordinator_state_registry_save(
        root,
        &BTreeMap::new(),
        &registry.to_value().unwrap(),
    )
    .unwrap();

    let route = super::instruction_route(root, "B")
        .unwrap()
        .expect("B waits on A");
    assert_eq!(route.owner_task, "A");
    assert!(route.owner_blocked);
    assert!(
        route.notice("B").contains("belongs to A"),
        "{}",
        route.notice("B")
    );
    assert!(super::instruction_route(root, "A").unwrap().is_none());

    // The first instruction lands on B; the corrected one on A replaces it.
    let first =
        super::submit_instruction(root, "B", "Keep the buttons", "", Default::default()).unwrap();
    assert!(first.withdrawn.is_empty());
    let second = super::submit_instruction(
        root,
        "A",
        "Keep the buttons; AC-02 must not require provider proof",
        "",
        Default::default(),
    )
    .unwrap();
    assert_eq!(
        second.withdrawn,
        vec![first.decision.id.clone()],
        "{:?}",
        second.notice()
    );
    assert!(second
        .notice()
        .unwrap()
        .contains("Replaced older instruction"));
    let store = Store::open(root).unwrap();
    assert_eq!(
        store.decision(&first.decision.id).unwrap().status,
        "withdrawn"
    );
    assert_ne!(
        store.decision(&second.decision.id).unwrap().status,
        "withdrawn"
    );
}

#[test]
fn a_resumed_task_whose_work_conflicts_with_merged_work_gets_one_resolution_phase() {
    use crate::coordinator::{conflict_repair, RuntimeStatus, WorkflowState};
    let (tmp, _store, _plan, mut registry, _p) = fixture();
    let root = tmp.path();
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    std::fs::write(root.join("shared.txt"), "base\n").unwrap();
    git(root, &["add", "shared.txt"]);
    git(root, &["commit", "-m", "Shared file"]);
    let kept = root.join(".macc/worktree/retained");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "retained-branch",
            kept.to_str().unwrap(),
            "main",
        ],
    );
    std::fs::write(kept.join("shared.txt"), "worker\n").unwrap();
    std::fs::write(root.join("shared.txt"), "reference\n").unwrap();
    git(root, &["commit", "-am", "Sibling task merged"]);
    {
        let task = registry.find_task_mut("A").unwrap();
        task.tool = Some("fake".into());
        task.set_workflow_state(WorkflowState::Blocked);
        task.task_runtime.set_status(RuntimeStatus::Idle);
        task.task_runtime.current_phase = Some("dev".into());
        task.task_runtime
            .extra
            .insert("decision_wait".into(), json!("context_refresh"));
        task.task_runtime
            .extra
            .insert("native_context_refresh".into(), json!(true));
        task.worktree = Some(
            serde_json::from_value(
                json!({"worktree_path":kept,"branch":"retained-branch","base_branch":"main"}),
            )
            .unwrap(),
        );
    }
    sync(root, &root.join("prd.json"), &mut registry).unwrap();
    let task = registry.find_task("A").unwrap();
    assert!(
        conflict_repair::repairing(task),
        "state={} error={:?} extra={:?}",
        task.state,
        task.task_runtime.last_error_message,
        task.task_runtime.extra.keys().collect::<Vec<_>>()
    );
    assert_eq!(task.workflow_state(), Some(WorkflowState::ChangesRequested));
    assert!(!task.task_runtime.extra.contains_key("decision_wait"));
    // The worker is untouched until the agent resolves it.
    assert_eq!(
        std::fs::read_to_string(kept.join("shared.txt")).unwrap(),
        "worker\n"
    );

    // Later refreshes leave the attempt alone.
    for _ in 0..3 {
        sync(root, &root.join("prd.json"), &mut registry).unwrap();
    }
    let task = registry.find_task("A").unwrap();
    assert!(conflict_repair::repairing(task));
    assert_eq!(task.workflow_state(), Some(WorkflowState::ChangesRequested));
}
