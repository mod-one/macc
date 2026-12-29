use macc_core::{
    coordinator::{decisions as dm, helpers, resume_check::DiagnosisSnapshot, session_identity},
    coordinator_storage::{
        CoordinatorRun, CoordinatorSnapshot, CoordinatorStorage, CoordinatorStoragePaths,
        SqliteStorage,
    },
    prd_queue,
    session_store::{self as ss, checkpoints as cp},
    ProjectPaths,
};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

const BRANCH: &str = "ai/future-ai/worker-01";

pub fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

pub fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn agent(root: &Path) -> Value {
    let runner = root.join(".macc/runner.sh");
    let fake = root.join(".macc/fake.sh");
    let library = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adapters/shared/performer_lib.sh"
    );
    executable(
        &runner,
        &format!(
            r#"#!/bin/bash
TOOL_ID=future-ai
TOOL_LOG_PREFIX=test
source '{library}' "$@"
"#
        ),
    );
    // Echo only ACKs from the actual invocation. Keep the process observable
    // until the supervisor confirms recovery, then stop short of acceptance.
    executable(
        &fake,
        r#"#!/bin/bash
set -eu
dir=$(dirname "$0")
printf '%s\n' "$PWD" "$(git rev-parse HEAD)" >> "$dir/launches"
printf '%s\n' "$@" | sed -n '/^MACC_CHECKPOINT_ACK: /p; /^MACC_DECISION_ACK: /p' | tee "$dir/ack"
for ((i=0; i<900; ++i)); do
    [[ -d "$dir" ]] || exit 1
    [[ -e "$dir/finish" ]] && break
    sleep 0.1
done
echo 'MACC_TASK_RESULT: precondition_unmet'
echo 'MACC_TASK_PRECONDITION: Fixture stops after acknowledgement'
"#,
    );
    let spec = json!({
        "api_version":"v1", "id":"future-ai", "display_name":"Fixture", "fields":[],
        "performer":{
            "runner":runner, "command":"bash", "args":[fake,"new"], "prompt":{"mode":"arg"},
            "session":{
                "enabled":true, "scope":"task_role_tool", "id_strategy":"generated",
                "create":{"command":"bash","args":[fake,"create","{session_id}"]},
                "resume":{"command":"bash","args":[fake,"resume","{session_id}"]}
            }
        }
    });
    fs::write(
        root.join(".macc/tools.d/future-ai.tool.yaml"),
        serde_yaml::to_string(&spec).unwrap(),
    )
    .unwrap();
    spec
}

fn project(root: &Path) -> macc_core::config::CanonicalConfig {
    for dir in [".macc/state", ".macc/tools.d", ".macc/home"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "Fixture"]);
    git(root, &["config", "user.email", "fixture@example.invalid"]);
    let paths = ProjectPaths::from_root(root);
    macc_core::init(&paths, false).unwrap();
    fs::write(
        &paths.config_path,
        r#"tools:
  enabled: [future-ai]
automation:
  coordinator:
    reference_branch: main
    prd_file: prd.json
    prd_files: [prd.json, future.json]
  supervisor:
    tool: future-ai
    watchdog_interval_seconds: 1
    max_restart_attempts: 2
    max_repair_rounds: 3
    intervention_timeout_seconds: 60
settings:
  offline: true
context_engine:
  enabled: false
code_intelligence:
  enabled: false
"#,
    )
    .unwrap();
    let mut config = macc_core::load_canonical_config(&paths.config_path).unwrap();
    config.automation.coordinator.as_mut().unwrap().decisions = Some(dm::Policy {
        enabled: true,
        human_question_min_risk: dm::Consultation::NeverAsk,
        ..Default::default()
    });
    macc_core::save_canonical_config(&paths, &config).unwrap();
    super::skills::local_mandatory_skill_fixtures(root);
    let prd = json!({
        "global_constraints":["Keep API"],
        "tasks":[
            {"id":"A", "title":"Keep work", "acceptance_criteria":[{"id":"AC1","text":"Validate"}],
             "device_phase":{"mode":"session","platform":"android","covers":["B"]}},
            {"id":"B", "title":"Covered", "acceptance_criteria":["Isolated"]}
        ]
    });
    fs::write(root.join("prd.json"), prd.to_string()).unwrap();
    fs::write(
        root.join("future.json"),
        r#"{"tasks":[{"id":"FUTURE","title":"Later"}]}"#,
    )
    .unwrap();
    let cfg = config.automation.coordinator.as_ref();
    prd_queue::save(
        root,
        &prd_queue::Progress {
            entries: prd_queue::validate(root, &cfg.unwrap().prd_files).unwrap(),
            next: 0,
            status: "blocked".into(),
            ..Default::default()
        },
    )
    .unwrap();
    fs::write(root.join("code.txt"), "original").unwrap();
    for i in 1..32 {
        fs::write(root.join(format!("tracked-{i}")), "original").unwrap();
    }
    git(root, &["add", "."]);
    git(root, &["add", "-f", ".macc/macc.yaml"]);
    git(root, &["commit", "-qm", "Base"]);
    config
}

pub fn setup(root: &Path) -> SqliteStorage {
    let mut config = project(root);
    let paths = ProjectPaths::from_root(root);
    let spec = agent(root);
    let worker = root.join(".macc/worktree/worker-01");
    git(
        root,
        &[
            "worktree",
            "add",
            "-qb",
            BRANCH,
            worker.to_str().unwrap(),
            "main",
        ],
    );
    let metadata = json!({
        "id":"worker-01","slug":"worker-01","tool":"future-ai","branch":BRANCH,"base":"main"
    });
    fs::write(worker.join(".macc/worktree.json"), metadata.to_string()).unwrap();
    fs::write(worker.join(".macc/tool.json"), spec.to_string()).unwrap();
    helpers::write_worktree_prd_for_task(&root.join("prd.json"), "A", &worker).unwrap();
    let preview = ss::migrate(root, false, None).unwrap();
    ss::migrate(root, true, Some(&preview.source_sha256)).unwrap();
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = CoordinatorSnapshot::empty();
    snapshot.registry.tasks=serde_json::from_value(json!([{
        "id":"A","state":"blocked","tool":"future-ai",
        "worktree":{"worktree_path":worker,"branch":BRANCH,"base_branch":"main"},
        "task_runtime":{
            "status":"failed","run_id":"old","coordinator_epoch":1,
            "claim_id":"retained-dev","completion_kind":"error_with_changes",
            "last_error_code":"E902","last_error_origin":"performer","last_error":"Acceptance incomplete"
        }
    },{"id":"B","state":"merged"}])).unwrap();
    db.save_snapshot(&snapshot).unwrap();
    let mut store = dm::Store::open(root).unwrap();
    let plan = store
        .ensure_plan(root, Path::new("prd.json"), "main", &snapshot.registry)
        .unwrap();
    let binding = retain_candidate(root, &worker, &spec);
    snapshot.registry.tasks[0]
        .task_runtime
        .extra
        .insert("decision_context".into(), binding);
    db.save_snapshot(&snapshot).unwrap();
    let task = &snapshot.registry.tasks[0];
    publish_answer(
        root,
        config.automation.coordinator.as_ref(),
        task,
        &mut store,
        &plan,
    );
    config
        .automation
        .supervisor
        .as_mut()
        .unwrap()
        .max_repair_rounds = 10;
    macc_core::save_canonical_config(&paths, &config).unwrap();
    git(root, &["add", "-f", ".macc/macc.yaml", "prd.json"]);
    git(
        root,
        &["commit", "-qm", "Delegated PRD and administrative change"],
    );
    assert_eq!(
        git(root, &["diff", "--name-only", BRANCH, "main"]),
        ".macc/macc.yaml\nprd.json"
    );
    db.upsert_coordinator_run(&CoordinatorRun {
        run_id: "old".into(),
        pid: 99999999,
        hostname: "test".into(),
        started_at: "2026-10-03T00:00:00Z".into(),
        last_tick_at: None,
        stopped_at: None,
        status: "blocked".into(),
        epoch: 1,
        version: "test".into(),
        stop_reason: Some("Acceptance incomplete".into()),
    })
    .unwrap();
    db
}

fn retain_candidate(root: &Path, worker: &Path, spec: &Value) -> Value {
    let request = cp::ContextRequest {
        identity: session_identity::identity(
            root,
            worker,
            "A",
            "performer",
            "future-ai",
            spec,
            &session_identity::SessionRouting {
                tier: "".into(),
                mode: "auto".into(),
            },
        )
        .unwrap(),
        phase: "dev".into(),
    };
    let prepared = cp::prepare(root, &request).unwrap();
    let lease = ss::acquire(
        root,
        &ss::AcquireRequest {
            identity: request.identity.clone(),
            request_id: uuid::Uuid::new_v4().to_string(),
            owner_pid: std::process::id().into(),
            preferred_provider_id: None,
            generate_provider_id: true,
            checkpoint_id: prepared.checkpoint_id.clone(),
        },
    )
    .unwrap();
    fs::write(worker.join("code.txt"), "staged retained correction").unwrap();
    git(worker, &["add", "code.txt"]);
    fs::write(worker.join("code.txt"), "unfinished retained correction").unwrap();
    for i in 1..32 {
        fs::write(worker.join(format!("tracked-{i}")), "change").unwrap();
    }
    for i in 0..1936 {
        fs::write(worker.join(format!("capture-{i}")), format!("evidence {i}")).unwrap();
    }
    let checkpoint = cp::finish(
        root,
        &cp::FinishRequest {
            key: lease.key.clone(),
            phase: "dev".into(),
            result: "interrupted".into(),
            acknowledged: false,
        },
    )
    .unwrap();
    ss::release(root, &lease.key, false).unwrap();
    let mut binding = checkpoint.decision_context.clone().unwrap();
    binding["attempt_id"] = json!("retained-dev");
    binding["phase"] = json!("dev");
    binding
}

fn publish_answer(
    root: &Path,
    cfg: Option<&macc_core::config::CoordinatorConfig>,
    task: &macc_core::coordinator::model::Task,
    store: &mut dm::Store,
    plan: &dm::Plan,
) {
    let diag = DiagnosisSnapshot::capture(root, cfg, std::slice::from_ref(task));
    let d = diag
        .ask_owner(
            root,
            cfg,
            task,
            &dm::OwnerQuestion {
                task_id: "A".into(),
                topic: "keep".into(),
                question: "Who may keep a message?".into(),
                context: "Retention scope missing".into(),
                investigated: vec!["Read the contract".into()],
                recommendation: "Confirm participant scope".into(),
            },
        )
        .unwrap();
    let p = dm::policy(root).unwrap();
    store
        .answer_details(
            &d.id,
            d.version,
            &dm::AnswerInput {
                text: "Revise the implementation notes and revalidate the retained correction"
                    .into(),
                ..Default::default()
            },
            "Human",
            &p,
        )
        .unwrap();
    let response = store
        .claim_supervisor_response("supervisor")
        .unwrap()
        .unwrap();
    store
        .record_supervisor_delivery(&response.job.id, "supervisor", "exact-prompt")
        .unwrap();
    let proposal = dm::SupervisorResponseProposal {
        classification: None,
        verification: None,
        acknowledgement: response.digest.clone(),
        interpretation: "Revised notes retain qualification obligations".into(),
        action: dm::SupervisorResponseAction::Replan,
        configuration: None,
        deferred_verifications: vec![],
        clarification: None,
        patch: Some(dm::Patch {
            plan_id: plan.id.clone(),
            base_graph_version: plan.graph_version,
            idempotency_key: response.job.id.clone(),
            reason: "Reviewed correction contract".into(),
            decision_refs: vec![],
            metadata_changes: Default::default(),
            operations: vec![dm::Operation::UpdateTask {
                task_id: "A".into(),
                changes: std::collections::BTreeMap::from([(
                    "acceptance_criteria".into(),
                    json!([{"id":"AC1","text":"Validate"},"Verify retention and sender veto"]),
                )]),
            }],
        }),
    };
    store
        .complete_supervisor_response(&response.job.id, "supervisor", &proposal)
        .unwrap();
    let job = store
        .supervisor_responses()
        .unwrap()
        .into_iter()
        .find(|job| job.id == response.job.id)
        .unwrap();
    assert_eq!(job.status, "applied", "{}", job.detail);
    let child = store
        .decision(job.proposal_decision_id.as_deref().unwrap())
        .unwrap();
    assert_eq!(child.resolution.unwrap().origin, "delegated_autonomous");
}
