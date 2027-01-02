//! Real supervisor/Git integration with unfinished work retained on its original branch.
use super::*;

fn attach_worker(root: &Path) -> std::path::PathBuf {
    let worker = root.join(".macc/worktree/worker-01");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "ai/fake/worker-01",
            worker.to_str().unwrap(),
        ],
    );
    std::fs::create_dir_all(worker.join(".macc")).unwrap();
    std::fs::write(
        worker.join("pending.txt"),
        "unfinished task implementation\n",
    )
    .unwrap();
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = db.load_snapshot().unwrap();
    let task = &mut snapshot.registry.tasks[0];
    task.worktree = Some(macc_core::coordinator::model::TaskWorktree {
        branch: Some("ai/fake/worker-01".into()),
        base_branch: Some("master".into()),
        worktree_path: Some(worker.to_string_lossy().into()),
        ..Default::default()
    });
    db.save_snapshot(&snapshot).unwrap();
    worker
}

#[test]
fn supervisor_integrates_only_prerequisite_then_resumes_original_dirty_branch() {
    let tmp = fixture(false);
    let root = tmp.path();
    let worker = attach_worker(root);
    edit_config(
        root,
        "    tool: fake\n",
        "    tool: fake\n    auto_restart: false\n    retain_repair_branches: true\n",
    );
    let supervisor = start(root);
    let r = settled(root, "repair_integrated");
    assert_eq!(
        std::fs::read_to_string(worker.join("pending.txt")).unwrap(),
        "unfinished task implementation\n"
    );
    assert_eq!(
        std::fs::read_to_string(worker.join("defect.txt")).unwrap(),
        "fixed\n"
    );
    assert!(!root.join("pending.txt").exists());
    assert_eq!(
        git_out(&worker, &["branch", "--show-current"]),
        "ai/fake/worker-01"
    );
    assert!(git_out(&worker, &["status", "--porcelain"]).contains("pending.txt"));
    let refs = git_out(
        root,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads/macc/supervisor/",
        ],
    );
    assert!(refs.contains("run-fixture-1"));
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(
        &ProjectPaths::from_root(root),
    ));
    let task = db.load_snapshot().unwrap().registry.tasks.remove(0);
    assert!(task.is_awaiting_repair_resume());
    assert!(r["intervention"]["restart_pid"].is_null());
    assert!(r["intervention"]["next_action"]
        .as_str()
        .unwrap()
        .contains("macc coordinator run"));
    let log = Path::new(r["intervention"]["log_dir"].as_str().unwrap());
    wait_for(|| {
        log.join("evidence/.macc/supervisor-staged-diff.txt")
            .exists()
    });
    drop(supervisor);
}

#[test]
fn copying_worker_implementation_into_repair_is_rejected_without_publication() {
    let tmp = fixture(false);
    let root = tmp.path();
    let worker = attach_worker(root);
    let script = root.join(".macc/fake-agent.sh");
    let original = std::fs::read_to_string(&script).unwrap();
    let needle = r"printf 'fixed\n' > defect.txt";
    assert!(original.contains(needle));
    let text = original.replace(
        needle,
        &format!(
            "{}; cp '{}' pending.txt",
            needle,
            worker.join("pending.txt").display()
        ),
    );
    std::fs::write(script, text).unwrap();
    let head = git_out(root, &["rev-parse", "HEAD"]);
    let supervisor = start(root);
    let r = settled(root, "escalated");
    assert!(r["intervention"]["detail"]
        .as_str()
        .unwrap()
        .contains("overlaps unfinished task ROOT"));
    assert_eq!(git_out(root, &["rev-parse", "HEAD"]), head);
    assert!(r["intervention"]["commit"].is_null());
    assert!(worker.join("pending.txt").exists());
    drop(supervisor);
}

#[test]
fn large_incident_reaches_real_arg_mode_tool_with_complete_file_evidence() {
    let tmp = fixture(false);
    let root = tmp.path();
    edit_config(
        root,
        "    tool: fake\n",
        "    tool: fake\n    auto_restart: false\n    retain_repair_branches: true\n",
    );
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut run = db.get_latest_coordinator_run().unwrap().unwrap();
    run.stop_reason = Some("mandatory incident evidence ".repeat(16000));
    db.upsert_coordinator_run(&run).unwrap();
    let script = root.join(".macc/fake-agent.sh");
    let text = std::fs::read_to_string(&script).unwrap().replace(
        "case \"$1\" in",
        r#"prompt=$1
case "$prompt" in
 *"Read the complete supervisor instructions"*)
   printf '%s' "${#prompt}" > "$(dirname "$0")/argument-length.txt"
   path=$(printf '%s' "$prompt" | sed 's/.*exactly: "\([^"]*\)". The file.*/\1/')
   prompt=$(cat "$path")
   printf '%s' "$prompt" | tail -c 200 > "$(dirname "$0")/complete-evidence.txt" ;;
esac
case "$prompt" in"#,
    );
    std::fs::write(script, text).unwrap();
    let supervisor = start(root);
    let r = settled(root, "repair_integrated");
    assert!(
        std::fs::read_to_string(root.join(".macc/argument-length.txt"))
            .unwrap()
            .parse::<usize>()
            .unwrap()
            < 1024
    );
    let log = Path::new(r["intervention"]["log_dir"].as_str().unwrap());
    assert!(
        std::fs::metadata(log.join("diagnosis-prompt.txt"))
            .unwrap()
            .len()
            > 131072
    );
    assert!(root.join(".macc/complete-evidence.txt").exists());
    drop(supervisor);
}

#[test]
fn supervisor_deletes_merged_repair_branches_by_default() {
    let tmp = fixture(false);
    let root = tmp.path();
    let _worker = attach_worker(root);
    edit_config(
        root,
        "    tool: fake\n",
        "    tool: fake\n    auto_restart: false\n",
    );
    let supervisor = start(root);
    let _r = settled(root, "repair_integrated");
    wait_for(|| !root.join(".macc/worktree/supervisor-01").exists());
    // Slot removal precedes branch pruning; wait for the complete cleanup.
    wait_for(|| {
        git_out(
            root,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads/macc/supervisor/",
            ],
        )
        .trim()
        .is_empty()
    });
    drop(supervisor);
}

#[test]
fn publication_wait_and_worker_start_ack_use_the_same_verified_candidate() {
    use macc_core::coordinator::decisions as dm;
    let tmp = fixture(false);
    let root = tmp.path();
    edit_config(root,"    reference_branch: master","    reference_branch: master\n    prd_file: prd.json\n    decisions:\n      enabled: true\n      human_question_min_risk: low");
    edit_config(
        root,
        "    tool: fake",
        "    tool: fake\n    auto_restart: false\n    max_repair_rounds: 1",
    );
    std::fs::write(
        root.join("prd.json"),
        r#"{"tasks":[{"id":"ROOT","title":"Repair prerequisite","dependencies":[]}]}"#,
    )
    .unwrap();
    git(root, &["commit", "-am", "Bind task plan"]);
    let worker = attach_worker(root);
    let old = git_out(root, &["rev-parse", "HEAD"]);
    let _supervisor = start(root);
    let waiting = settled(root, "awaiting_approval");
    let commit = waiting["intervention"]["commit"].as_str().unwrap();
    assert_eq!(git_out(root, &["rev-parse", "HEAD"]), old);
    assert_eq!(git_out(&worker, &["rev-parse", "HEAD"]), old);
    let (mut store, plan) = dm::active_plan(root).unwrap();
    let policy = dm::policy(root).unwrap();
    let d = store
        .decisions(&plan.id)
        .unwrap()
        .into_iter()
        .find(|d| d.request.idempotency_key.contains(commit))
        .unwrap();
    assert_eq!(d.status, "pending_human");
    // Operators can have requeued a retained worker by the time publication is approved.
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = db.load_snapshot().unwrap();
    snapshot.registry.find_task_mut("ROOT").unwrap().state = "todo".into();
    db.save_snapshot(&snapshot).unwrap();
    std::fs::write(root.join("parallel.txt"), "separate delivery").unwrap();
    git(root, &["add", "parallel.txt"]);
    git(root, &["commit", "-qm", "Independent delivery"]);
    store
        .answer_structured(
            &d.id,
            d.version,
            "Publish this verified version",
            Some(format!("publish-{commit}")),
            "Operator",
            false,
            &policy,
        )
        .unwrap();
    let deferred = settled(root, "integration_deferred");
    assert_eq!(deferred["intervention"]["commit"], commit);
    assert_eq!(git_out(root, &["show", "HEAD:defect.txt"]), "broken");
    git(root, &["merge", "--no-edit", commit]);
    let integrated = settled(root, "repair_integrated");
    assert_eq!(integrated["intervention"]["commit"], commit);
    assert_eq!(integrated["intervention"]["repair_rounds"], 1);
    assert_eq!(git_out(&worker, &["show", "HEAD:defect.txt"]), "fixed");
    assert!(worker.join("pending.txt").exists());
    let (unack, _) = store
        .issue(&plan, "ROOT", "no-start-ack", "dev", &worker, &policy)
        .unwrap();
    store
        .issued(&plan.id, "no-start-ack", "dev", &unack.render(), &policy)
        .unwrap();
    assert!(store
        .complete(
            &plan.id,
            "no-start-ack",
            "dev",
            &format!("MACC_DECISION_ACK: {}", unack.context_digest),
            &policy
        )
        .is_err());
    let (ctx, _) = store
        .issue(&plan, "ROOT", "fresh-attempt", "dev", &worker, &policy)
        .unwrap();
    assert_eq!(ctx.repair.as_ref().unwrap().candidate, commit);
    assert!(ctx.render().contains("decisions acknowledge-repair"));
    store
        .issued(&plan.id, "fresh-attempt", "dev", &ctx.render(), &policy)
        .unwrap();
    assert!(store
        .acknowledge_repair_start(&plan.id, "fresh-attempt", "dev", "wrong-digest")
        .is_err());
    std::fs::write(worker.join("defect.txt"), "stale").unwrap();
    assert!(store
        .acknowledge_repair_start(&plan.id, "fresh-attempt", "dev", &ctx.context_digest)
        .is_err());
    git(&worker, &["restore", "--", "defect.txt"]);
    std::fs::write(
        worker.join("premature.txt"),
        "work started before acknowledgement",
    )
    .unwrap();
    assert!(store
        .acknowledge_repair_start(&plan.id, "fresh-attempt", "dev", &ctx.context_digest)
        .is_err());
    std::fs::remove_file(worker.join("premature.txt")).unwrap();
    store
        .acknowledge_repair_start(&plan.id, "fresh-attempt", "dev", &ctx.context_digest)
        .unwrap();
    let receipt = store
        .complete(
            &plan.id,
            "fresh-attempt",
            "dev",
            &format!("MACC_DECISION_ACK: {}", ctx.context_digest),
            &policy,
        )
        .unwrap();
    assert!(receipt.repair_ack_at.is_some() && receipt.acknowledged);
}

#[test]
fn disabled_decision_policy_still_delivers_and_checks_the_worker_handoff() {
    use macc_core::coordinator::decisions as dm;
    let tmp = fixture(false);
    let root = tmp.path();
    edit_config(
        root,
        "    tool: fake",
        "    tool: fake\n    auto_restart: false",
    );
    std::fs::write(
        root.join("prd.json"),
        r#"{"tasks":[{"id":"ROOT","title":"Repair prerequisite","dependencies":[]}]}"#,
    )
    .unwrap();
    git(root, &["commit", "-am", "Bind task plan"]);
    let worker = attach_worker(root);
    let _supervisor = start(root);
    let report = settled(root, "repair_integrated");
    let (context, _) = dm::prepare_context(root, "ROOT", "dev", &worker, "resumed")
        .unwrap()
        .unwrap();
    assert_eq!(
        context.repair.as_ref().unwrap().candidate,
        report["intervention"]["commit"]
    );
    assert!(!context.policy.enabled);
    assert!(!context.render().contains("decisions request"));
    let prompt = worker.join(".macc/prompt.txt");
    std::fs::write(&prompt, context.render()).unwrap();
    let command = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_macc"))
            .current_dir(&worker)
            .env("MACC_DECISION_ROOT", root)
            .env("MACC_DECISION_PLAN", &context.plan_id)
            .env("MACC_DECISION_ATTEMPT", "resumed")
            .env("MACC_DECISION_PHASE", "dev")
            .arg("decisions")
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        vec!["receipt", "--prompt-file", prompt.to_str().unwrap()],
        vec!["acknowledge-repair", &context.context_digest],
    ] {
        let out = command(&args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    // A failed launch in the next coordinator epoch still owns this same
    // publication. Recover its handoff without invoking repair or verification.
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = db.load_snapshot().unwrap();
    let task = snapshot.registry.find_task_mut("ROOT").unwrap();
    task.state = "blocked".into();
    task.task_runtime.last_error = Some(format!(
        "{}: worker revision changed",
        dm::REPAIR_HANDOFF_CODE
    ));
    db.save_snapshot(&snapshot).unwrap();
    let mut run = db.get_latest_coordinator_run().unwrap().unwrap();
    run.epoch += 1;
    db.upsert_coordinator_run(&run).unwrap();
    wait_for(|| {
        super::report(root).is_some_and(|r| {
            r["intervention"]["incident"]["epoch"] == run.epoch
                && r["intervention"]["status"] == "repair_integrated"
        })
    });
    let resumed = super::report(root).unwrap();
    assert_eq!(
        resumed["intervention"]["commit"],
        context.repair.as_ref().unwrap().candidate
    );
    let log = Path::new(resumed["intervention"]["log_dir"].as_str().unwrap());
    assert!(!log.join("repair-prompt.txt").exists());
    assert!(!log.join("verification-prompt.txt").exists());
    assert!(dm::active_plan(root).is_err());
}

#[test]
fn protocol_retry_then_three_way_worker_correction_never_publishes_worker_changes() {
    let tmp = fixture(false);
    let root = tmp.path();
    std::fs::write(root.join("defect.txt"), "broken\na\nb\nc\nd\ne\nold\n").unwrap();
    git(root, &["commit", "-qam", "base"]);
    let head = git_out(root, &["rev-parse", "HEAD"]);
    let worker = attach_worker(root);
    std::fs::write(worker.join("defect.txt"), "broken\na\nb\nc\nd\ne\nworker\n").unwrap();
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = db.load_snapshot().unwrap();
    let rt = &mut snapshot.registry.tasks[0].task_runtime;
    rt.last_error_code = Some("E902".into());
    rt.completion_kind = Some("error_with_changes".into());
    rt.unmet_preconditions.clear();
    rt.retries = Some(1);
    db.save_snapshot(&snapshot).unwrap();
    edit_config(
        root,
        "    tool: fake\n",
        "    tool: fake\n    auto_restart: false\n",
    );
    edit_config(
        root,
        "test $(cat defect.txt) = fixed",
        "grep -q fixed defect.txt && grep -q worker defect.txt && test -f pending.txt",
    );
    let script = root.join(".macc/fake-agent.sh");
    let text=std::fs::read_to_string(&script).unwrap()
        .replace("*\"Diagnose first\"*",r#"*"PROTOCOL CORRECTION ONLY"*"#)
        .replace("*\"authorized MACC supervisor repair agent\"*","*\"Diagnose first\"*) echo '{' > .macc/supervisor-diagnosis.json ;;\n *\"authorized MACC supervisor repair agent\"*")
        .replace(r"printf 'fixed\n' > defect.txt","sed -i 's/broken/fixed/' defect.txt");
    std::fs::write(&script, text).unwrap();
    let _supervisor = start(root);
    let report = settled(root, "ready_to_resume");
    assert_eq!(report["intervention"]["repair_rounds"], 1);
    assert!(report["intervention"]["commit"].is_null());
    assert_eq!(git_out(root, &["rev-parse", "HEAD"]), head);
    assert_eq!(git_out(&worker, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        std::fs::read_to_string(worker.join("defect.txt")).unwrap(),
        "fixed\na\nb\nc\nd\ne\nworker\n"
    );
    assert_eq!(db.load_snapshot().unwrap().registry.tasks[0].state, "todo");
}

#[test]
fn unreadable_aggregate_does_not_consume_or_block_independent_repairs() {
    let tmp = fixture(false);
    let root = tmp.path();
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(
        &ProjectPaths::from_root(root),
    ));
    let mut snapshot = db.load_snapshot().unwrap();
    let mut other = snapshot.registry.tasks[0].clone();
    other.id = "OTHER".into();
    snapshot.registry.tasks.push(other);
    db.save_snapshot(&snapshot).unwrap();
    edit_config(
        root,
        "    tool: fake\n",
        "    tool: fake\n    auto_restart: false\n",
    );
    let script = root.join(".macc/fake-agent.sh");
    let text=std::fs::read_to_string(&script).unwrap()
        .replace("*\"Diagnose first\"*",r#"*"ISOLATED DIAGNOSIS"*"Diagnose only ROOT"*"#)
        .replace("*\"Independently verify\"*",r#"*"Diagnose first"*) echo '{' > .macc/supervisor-diagnosis.json ;;
 *"Independently verify"*) echo '{"candidate_verdict":"verified","explanation":"fixture root corrected and regression command passed",}' > .macc/supervisor-verification.json ;;
 *"PROTOCOL CORRECTION ONLY"*"independent verification"*"#);
    std::fs::write(&script, text).unwrap();
    let _supervisor = start(root);
    let report = settled(root, "repair_integrated");
    assert_eq!(report["intervention"]["repair_rounds"], 1);
    assert_eq!(
        report["intervention"]["diagnosis"]["task_ids"],
        serde_json::json!(["ROOT"])
    );
    assert_eq!(
        db.load_snapshot()
            .unwrap()
            .registry
            .find_task("OTHER")
            .unwrap()
            .state,
        "blocked"
    );
}

#[test]
fn rejected_worker_patch_survives_a_budget_commit_and_restarts_at_last_finding() {
    let tmp = fixture(true);
    let root = tmp.path();
    edit_config(
        root,
        "    tool: fake\n",
        "    tool: fake\n    auto_restart: false\n    max_repair_rounds: 1\n",
    );
    edit_config(
        root,
        "test $(cat defect.txt) = fixed",
        "grep -q fixed defect.txt && grep -q worker defect.txt && test -f pending.txt",
    );
    std::fs::write(root.join("defect.txt"), "broken\na\nb\nc\nd\ne\nold\n").unwrap();
    git(root, &["add", "-f", ".macc/macc.yaml", "defect.txt"]);
    git(root, &["commit", "-qm", "tracked supervisor settings"]);
    let worker = attach_worker(root);
    std::fs::write(worker.join("defect.txt"), "broken\na\nb\nc\nd\ne\nworker\n").unwrap();
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = db.load_snapshot().unwrap();
    let rt = &mut snapshot.registry.tasks[0].task_runtime;
    rt.last_error_code = Some("E902".into());
    rt.completion_kind = Some("error_with_changes".into());
    rt.unmet_preconditions.clear();
    db.save_snapshot(&snapshot).unwrap();
    let script = root.join(".macc/fake-agent.sh");
    let text = std::fs::read_to_string(&script)
        .unwrap()
        .replace(
            r"printf 'fixed\n' > defect.txt",
            "sed -i 's/broken/fixed/' defect.txt",
        )
        .replace(
            "fixture root corrected and regression command passed",
            "also fix second regression",
        );
    std::fs::write(&script, &text).unwrap();
    let supervisor = start(root);
    let first = settled(root, "escalated");
    assert!(
        first["intervention"]["detail"]
            .as_str()
            .unwrap()
            .contains("also fix second regression"),
        "{first}"
    );
    drop(supervisor);
    let slot = Path::new(first["intervention"]["worktree"].as_str().unwrap());
    assert!(git_out(&worker, &["status", "--short"]).contains("pending.txt"));
    edit_config(root, "max_repair_rounds: 1", "max_repair_rounds: 3");
    git(root, &["commit", "-qam", "raise only repair budget"]);
    let head = git_out(root, &["rev-parse", "HEAD"]);
    let config = std::fs::read(root.join(".macc/macc.yaml")).unwrap();
    std::fs::write(slot.join(".macc/macc.yaml"), &config).unwrap();
    std::fs::write(
        slot.join(".macc/supervisor-config.sha256"),
        macc_core::coordinator::decisions::evidence_digest(&config),
    )
    .unwrap();
    git(slot, &["add", "-f", ".macc/macc.yaml"]);
    let text=text.replace("defective","verified").replace("sed -i 's/broken/fixed/' defect.txt",r#"grep -q fixed defect.txt && echo "$1" | grep -q 'also fix second regression' && echo extra > regression.txt"#);
    std::fs::write(&script, text).unwrap();
    let _next = start(root);
    let report = settled(root, "ready_to_resume");
    assert_eq!(
        report["technical_recovery"]["reference"]["kind"],
        "administrative"
    );
    assert_eq!(report["intervention"]["repair_rounds"], 1);
    assert_eq!(git_out(&worker, &["rev-parse", "HEAD"]), head);
    assert!(worker.join("regression.txt").is_file());
    assert!(worker.join("pending.txt").is_file());
    assert_eq!(
        std::fs::read_to_string(worker.join("defect.txt")).unwrap(),
        "fixed\na\nb\nc\nd\ne\nworker\n"
    );
    assert_eq!(git_out(root, &["rev-parse", "HEAD"]), head);
    assert_eq!(db.load_snapshot().unwrap().registry.tasks[0].state, "todo");
}

#[test]
fn scoped_merge_retry_after_technical_failure_preserves_the_source_round() {
    let tmp = fixture(false);
    let root = tmp.path();
    let worker = attach_worker(root);
    std::fs::write(worker.join("defect.txt"), "worker\n").unwrap();
    git(&worker, &["commit", "-qam", "partial worker delivery"]);
    let worker_head = git_out(&worker, &["rev-parse", "HEAD"]);
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = db.load_snapshot().unwrap();
    let rt = &mut snapshot.registry.tasks[0].task_runtime;
    rt.last_error_code = Some("E902".into());
    rt.completion_kind = Some("error_with_changes".into());
    rt.unmet_preconditions.clear();
    db.save_snapshot(&snapshot).unwrap();
    edit_config(
        root,
        "    tool: fake\n",
        "    tool: fake\n    auto_restart: false\n    max_repair_rounds: 3\n",
    );
    edit_config(
        root,
        "test $(cat defect.txt) = fixed",
        "grep -q 'worker fixed' defect.txt",
    );
    let script = root.join(".macc/fake-agent.sh");
    let original = std::fs::read_to_string(&script).unwrap();
    let interrupted = original.replace(
        " *) exit 9 ;;",
        r#" *"Resolve only the merge conflicts"*) exit 0 ;;
 *) exit 9 ;;"#,
    );
    std::fs::write(&script, &interrupted).unwrap();
    let first = start(root);
    let blocked = settled(root, "escalated");
    assert!(
        blocked["intervention"]["detail"]
            .as_str()
            .unwrap()
            .contains("MACC-REPAIR-CONFLICT"),
        "{blocked}"
    );
    assert_eq!(blocked["technical_recovery"]["conflict_attempts"], 3);
    assert_eq!(blocked["intervention"]["repair_rounds"], 1);
    drop(first);
    assert_eq!(
        std::fs::read_to_string(worker.join("defect.txt")).unwrap(),
        "worker\n"
    );
    let resolved=interrupted.replace(r#"conflicts"*) exit 0"#,r#"conflicts"*) test -d .git && grep -q '^<<<<<<< ' defect.txt && echo 'worker fixed' > defect.txt"#);
    std::fs::write(&script, resolved).unwrap();
    edit_config(
        root,
        "watchdog_interval_seconds: 1",
        "watchdog_interval_seconds: 2",
    );
    let _next = start(root);
    let report = settled(root, "ready_to_resume");
    assert_eq!(report["technical_recovery"]["conflict_attempts"], 1);
    assert_eq!(report["intervention"]["repair_rounds"], 0);
    assert_eq!(
        std::fs::read_to_string(worker.join("defect.txt")).unwrap(),
        "worker fixed\n"
    );
    assert_eq!(git_out(&worker, &["rev-parse", "HEAD"]), worker_head);
    assert_eq!(git_out(root, &["show", "HEAD:defect.txt"]), "broken");
}

/// Introduce overlap during approval, after the source candidate was checked.
/// Its exact commit must remain the only delivery on master.
fn joint_repair(accept: bool) {
    use macc_core::coordinator::decisions as dm;
    let tmp = fixture(false);
    let root = tmp.path();
    edit_config(root,"    reference_branch: master","    reference_branch: master\n    prd_file: prd.json\n    decisions:\n      enabled: true\n      human_question_min_risk: low");
    edit_config(
        root,
        "    tool: fake",
        "    tool: fake\n    auto_restart: false\n    max_repair_rounds: 1",
    );
    edit_config(
        root,
        "test $(cat defect.txt) = fixed",
        "grep -qx fixed defect.txt",
    );
    std::fs::write(
        root.join("prd.json"),
        r#"{"tasks":[{"id":"ROOT","title":"Repair prerequisite","dependencies":[]}]}"#,
    )
    .unwrap();
    git(root, &["commit", "-am", "Bind task plan"]);
    let script = root.join(".macc/fake-agent.sh");
    let agent=std::fs::read_to_string(&script).unwrap().replace("case \"$1\" in",r#"case "$1" in
 *"Resolve only the merge conflicts"*) grep -q '^<<<<<<<' defect.txt; printf 'fixed\nworker\n' > defect.txt ;;
 *"Independently verify the combined"*) grep -qx worker defect.txt; grep -qx fixed defect.txt; printf '%s' '{"candidate_verdict":"VERDICT","explanation":"checked both changes"}' > .macc/supervisor-verification.json ;;"#)
    .replace("VERDICT",if accept {"verified"}else{"defective"});
    std::fs::write(script, agent).unwrap();
    let worker = attach_worker(root);
    let _supervisor = start(root);
    let waiting = settled(root, "awaiting_approval");
    let commit = waiting["intervention"]["commit"].as_str().unwrap();
    let (mut store, plan) = dm::active_plan(root).unwrap();
    let policy = dm::policy(root).unwrap();
    let d = store
        .decisions(&plan.id)
        .unwrap()
        .into_iter()
        .find(|d| d.request.idempotency_key.contains(commit))
        .unwrap();
    std::fs::write(worker.join("defect.txt"), "worker\n").unwrap();
    git(&worker, &["commit", "-am", "Retained task changes"]);
    let old = git_out(&worker, &["rev-parse", "HEAD"]);
    store
        .answer_structured(
            &d.id,
            d.version,
            "Publish this verified version",
            Some(format!("publish-{commit}")),
            "Operator",
            false,
            &policy,
        )
        .unwrap();
    let result = settled(
        root,
        if accept {
            "repair_integrated"
        } else {
            "resume_pending"
        },
    );
    assert_eq!(git_out(root, &["rev-parse", "HEAD"]), commit);
    assert_eq!(git_out(root, &["show", "HEAD:defect.txt"]), "fixed");
    assert!(worker.join("pending.txt").exists());
    if !accept {
        assert!(result["intervention"]["detail"]
            .as_str()
            .unwrap()
            .contains("checked both changes"));
        assert_eq!(git_out(&worker, &["rev-parse", "HEAD"]), old);
        assert_eq!(
            std::fs::read_to_string(worker.join("defect.txt")).unwrap(),
            "worker\n"
        );
        return;
    }
    assert_eq!(git_out(&worker, &["rev-parse", "HEAD^1"]), old);
    assert_eq!(
        git_out(&worker, &["show", "HEAD:defect.txt"]),
        "fixed\nworker"
    );
    let (ctx, _) = store
        .issue(&plan, "ROOT", "joint", "dev", &worker, &policy)
        .unwrap();
    assert!(ctx.repair.as_ref().unwrap().integrated.is_some());
    store
        .issued(&plan.id, "joint", "dev", &ctx.render(), &policy)
        .unwrap();
    store
        .acknowledge_repair_start(&plan.id, "joint", "dev", &ctx.context_digest)
        .unwrap();
}

#[test]
fn published_conflict_is_verified_and_acknowledged_on_the_original_worker() {
    joint_repair(true);
}

#[test]
fn rejected_combination_preserves_the_original_worker_and_publication() {
    joint_repair(false);
}

#[test]
fn documentation_handoff_retries_only_the_residual_conflict_and_validates_each_delta() {
    let tmp = fixture(false);
    let root = tmp.path();
    std::fs::write(root.join("mobile.md"), "original\n").unwrap();
    std::fs::write(
        root.join("prd.json"),
        r#"{"tasks":[{"id":"ROOT"}],"execution_policy":{"authority":"reference-mobile.html"}}"#,
    )
    .unwrap();
    git(root, &["add", "mobile.md", "prd.json"]);
    git(root, &["commit", "-qm", "mockup contract"]);
    let worker = attach_worker(root);
    std::fs::write(worker.join("defect.txt"), "worker\n").unwrap();
    std::fs::write(worker.join("mobile.md"), "worker fact\n").unwrap();
    let paths = ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    let mut snapshot = db.load_snapshot().unwrap();
    let task = &mut snapshot.registry.tasks[0];
    task.category = Some("documentation".into());
    task.extra.insert(
        "spec_targets".into(),
        serde_json::json!({"documents":["defect.txt","mobile.md","calendar.md"]}),
    );
    task.extra.insert(
        "steps".into(),
        serde_json::json!(["Read MOB-EVT-04 as the functional authority. Documentation only."]),
    );
    let rt = &mut task.task_runtime;
    rt.last_error_code = Some("E902".into());
    rt.completion_kind = Some("error_with_changes".into());
    rt.unmet_preconditions.clear();
    db.save_snapshot(&snapshot).unwrap();
    edit_config(
        root,
        "    tool: fake\n",
        "    tool: fake\n    auto_restart: false\n    max_repair_rounds: 2\n",
    );
    edit_config(root,"test $(cat defect.txt) = fixed","grep -qx 'worker fixed' defect.txt && grep -qx 'combined fact' mobile.md && test ! -f tests/legacy.py");
    let script = root.join(".macc/fake-agent.sh");
    let contents = r#"#!/bin/sh
set -eu
case "$1" in
 *"Diagnose first"*) echo '{"summary":"repair documentation","repairable":true,"task_ids":["ROOT"]}' > .macc/supervisor-diagnosis.json ;;
 *"authorized MACC supervisor repair agent"*)
    echo "$1" | grep -q 'MOB-EVT-04'
    if test -f tests/legacy.py; then
        echo 'calendar rule' > calendar.md
    else
        mkdir -p tests
        echo 'not authorized' > tests/legacy.py
        echo 'supervisor' > defect.txt
        echo 'incoming fact' > mobile.md
    fi ;;
 *"Resolve only the merge conflicts"*)
    echo "$1" | grep -q 'MOB-EVT-04'
    echo "$1" | grep -q 'reference-mobile.html'
    if grep -q '^<<<<<<<' defect.txt; then
        echo 'worker fixed' > defect.txt
    else
        grep -qx 'worker fixed' defect.txt
        echo "$1" | grep -Fq 'paths: ["mobile.md"]'
        grep -q '^<<<<<<<' mobile.md
        echo 'combined fact' > mobile.md
    fi ;;
 *"Independently verify"*)
    test ! -e tests/legacy.py
    if test -f calendar.md; then
        echo '{"candidate_verdict":"verified","explanation":"Both resolutions and calendar rule checked"}'
    else
        echo '{"candidate_verdict":"defective","explanation":"missing calendar rule"}'
    fi > .macc/supervisor-verification.json ;;
 *) exit 9 ;;
esac
"#;
    std::fs::write(script, contents).unwrap();
    let _run = start(root);
    let result = settled(root, "ready_to_resume");
    assert_eq!(result["technical_recovery"]["conflict_attempts"], 2);
    assert_eq!(result["intervention"]["repair_rounds"], 2);
    let repair = Path::new(result["intervention"]["worktree"].as_str().unwrap());
    assert!(repair.join("tests/legacy.py").is_file());
    assert!(!worker.join("tests/legacy.py").exists());
    for name in ["mobile.md", "defect.txt", "calendar.md"] {
        assert!(worker.join(name).exists());
    }
    assert_eq!(
        std::fs::read_to_string(worker.join("mobile.md")).unwrap(),
        "combined fact\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("mobile.md")).unwrap(),
        "original\n"
    );
}
