//! Refresh idempotence: with unchanged inputs, the coordinator's periodic
//! refresh must not record new events, mint recovery refs, change task state
//! or touch retained work. A refresh that is not idempotent becomes a loop
//! (one event and one backup ref every cycle), so every scenario that parks
//! a task is checked here.
use super::*;
use crate::coordinator::model::TaskRegistry;
use crate::coordinator::{RuntimeStatus, WorkflowState};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Everything a refresh could change.
#[derive(Debug, PartialEq)]
struct Observed {
    jsonl_events: usize,
    stored_events: usize,
    refs: String,
    registry: Value,
    worktrees: Vec<(PathBuf, String, String)>,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn observe(root: &Path, registry: &TaskRegistry, worktrees: &[&Path]) -> Observed {
    let storage = crate::coordinator_storage::CoordinatorStoragePaths::from_project_paths(
        &crate::ProjectPaths::from_root(root),
    );
    let stored_events = if storage.sqlite_path.exists() {
        crate::coordinator_storage::SqliteStorage::new(storage)
            .load_events_after(0, 1_000_000)
            .map(|e| e.len())
            .unwrap_or_default()
    } else {
        0
    };
    Observed {
        jsonl_events: std::fs::read_to_string(root.join(".macc/log/events.jsonl"))
            .unwrap_or_default()
            .lines()
            .count(),
        stored_events,
        refs: git(
            root,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/macc",
            ],
        ),
        registry: registry.to_value().unwrap(),
        worktrees: worktrees
            .iter()
            .map(|w| {
                (
                    w.to_path_buf(),
                    git(w, &["rev-parse", "HEAD"]),
                    crate::git::worktree_content_tree(w).unwrap(),
                )
            })
            .collect(),
    }
}

/// The harness: settle once, then refresh `rounds` more times with unchanged
/// inputs and require that nothing observable changes.
fn assert_refresh_idempotent(
    root: &Path,
    registry: &mut TaskRegistry,
    worktrees: &[&Path],
    rounds: usize,
) -> Observed {
    let prd = root.join("prd.json");
    runtime::sync(root, &prd, registry).unwrap();
    let settled = observe(root, registry, worktrees);
    for round in 1..=rounds {
        runtime::sync(root, &prd, registry).unwrap();
        let now = observe(root, registry, worktrees);
        if now != settled {
            let diff = |a: &Value, b: &Value| -> Vec<String> {
                let (Some(a), Some(b)) = (a["tasks"].as_array(), b["tasks"].as_array()) else {
                    return vec!["registry shape".into()];
                };
                a.iter()
                    .zip(b)
                    .filter(|(x, y)| x != y)
                    .map(|(x, y)| format!("{}:\n  before {x}\n  after  {y}", x["id"]))
                    .collect()
            };
            panic!(
                "refresh round {round} is not idempotent:\n events {}/{} -> {}/{}\n refs changed: {}\n worktrees changed: {}\n tasks changed: {:#?}",
                settled.jsonl_events,
                settled.stored_events,
                now.jsonl_events,
                now.stored_events,
                settled.refs != now.refs,
                settled.worktrees != now.worktrees,
                diff(&settled.registry, &now.registry),
            );
        }
    }
    settled
}

fn fixture() -> (tempfile::TempDir, Store, Plan, TaskRegistry, Policy) {
    let (tmp, store, plan, registry, p) = super::tests::fixture();
    std::fs::write(
        tmp.path().join("prd.json"),
        serde_json::to_vec(&plan.graph).unwrap(),
    )
    .unwrap();
    std::fs::write(tmp.path().join(".gitignore"), ".macc/\n").unwrap();
    git(tmp.path(), &["add", "prd.json", ".gitignore"]);
    git(tmp.path(), &["commit", "-m", "Fixture requirements"]);
    crate::coordinator::state::coordinator_state_registry_save(
        tmp.path(),
        &Default::default(),
        &registry.to_value().unwrap(),
    )
    .unwrap();
    (tmp, store, plan, registry, p)
}

/// Task A keeps uncommitted work on `shared.txt` in a retained worktree;
/// `conflict` makes a sibling merge a different change to the same line.
fn retained(root: &Path, registry: &mut TaskRegistry, conflict: bool) -> PathBuf {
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
    if conflict {
        std::fs::write(root.join("shared.txt"), "reference\n").unwrap();
        git(root, &["commit", "-am", "Sibling task merged"]);
    }
    let task = registry.find_task_mut("A").unwrap();
    task.tool = Some("fake".into());
    task.task_runtime.current_phase = Some("dev".into());
    task.worktree = Some(
        serde_json::from_value(
            json!({"worktree_path":kept,"branch":"retained-branch","base_branch":"main"}),
        )
        .unwrap(),
    );
    kept
}

#[test]
fn a_task_without_decisions_or_retained_work_is_a_fixed_point() {
    let (tmp, _store, _plan, mut registry, _p) = fixture();
    assert_refresh_idempotent(tmp.path(), &mut registry, &[], 5);
}

#[test]
fn a_task_waiting_on_a_pending_decision_is_a_fixed_point() {
    let (tmp, mut store, plan, mut registry, p) = fixture();
    let request: Request = serde_json::from_value(json!({"idempotency_key":"pending","task_id":"A","question":"Which callback contract applies?","context":"Two contracts exist","recommendation":"Use the documented one","investigated":["Read both contracts"],"risk":"high","impact":{"evidence":["Both are referenced"]}})).unwrap();
    store
        .submit(&plan, request, "agent:A", "agent", &p)
        .unwrap();
    let observed = assert_refresh_idempotent(tmp.path(), &mut registry, &[], 5);
    assert_ne!(observed.registry["tasks"][0]["state"], "todo");
}

#[test]
fn a_blocked_retained_conflict_is_a_fixed_point() {
    // The regression this harness exists for: a conflicting retained handoff
    // used to mint a backup ref and a task_blocked event every 3 seconds.
    let (tmp, mut store, plan, mut registry, p) = fixture();
    let root = tmp.path();
    let kept = retained(root, &mut registry, true);
    {
        let task = registry.find_task_mut("A").unwrap();
        task.state = "in_progress".into();
        task.task_runtime.pid = Some(std::process::id() as i64);
    }
    let r: Request = serde_json::from_value(json!({"idempotency_key":"replan","topic":"replan","task_id":"A","question":"Should AC-02 accept unavailable provider feedback?","context":"Provider callbacks are postponed","investigated":["Probed both callback routes"],"recommendation":"Revise AC-02","risk":"high","impact":{"shared_contract":true,"evidence":["Callback routes return 404"]}})).unwrap();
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
    runtime::sync(root, &root.join("prd.json"), &mut registry).unwrap();
    {
        let task = registry.find_task_mut("A").unwrap();
        task.task_runtime.pid = None;
        task.set_workflow_state(WorkflowState::Todo);
        task.task_runtime.set_status(RuntimeStatus::Idle);
    }
    let observed = assert_refresh_idempotent(root, &mut registry, &[&kept], 10);
    assert_eq!(observed.registry["tasks"][0]["state"], "blocked");
}

#[test]
fn an_automatic_conflict_resolution_attempt_is_a_fixed_point_until_it_runs() {
    let (tmp, _store, _plan, mut registry, _p) = fixture();
    let root = tmp.path();
    let kept = retained(root, &mut registry, true);
    {
        let task = registry.find_task_mut("A").unwrap();
        task.set_workflow_state(WorkflowState::Blocked);
        task.task_runtime.set_status(RuntimeStatus::Idle);
        task.task_runtime
            .extra
            .insert("decision_wait".into(), json!("context_refresh"));
        task.task_runtime
            .extra
            .insert("native_context_refresh".into(), json!(true));
    }
    let observed = assert_refresh_idempotent(root, &mut registry, &[&kept], 10);
    assert_eq!(observed.registry["tasks"][0]["state"], "changes_requested");
}

#[test]
fn a_resumable_retained_handoff_is_a_fixed_point() {
    let (tmp, _store, _plan, mut registry, _p) = fixture();
    let root = tmp.path();
    let kept = retained(root, &mut registry, false);
    {
        let task = registry.find_task_mut("A").unwrap();
        task.set_workflow_state(WorkflowState::Blocked);
        task.task_runtime.set_status(RuntimeStatus::Idle);
        task.task_runtime
            .extra
            .insert("decision_wait".into(), json!("context_refresh"));
        task.task_runtime
            .extra
            .insert("native_context_refresh".into(), json!(true));
    }
    let observed = assert_refresh_idempotent(root, &mut registry, &[&kept], 10);
    assert_eq!(observed.registry["tasks"][0]["state"], "todo");
}
