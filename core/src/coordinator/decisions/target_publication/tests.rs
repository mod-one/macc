use super::*;

const TARGET: &str = "release/014_evidence.json";
const OTHER: &str = "014_evidence.json";

fn setup(root: &Path) -> serde_json::Value {
    let graph = json!({"tasks":[
        {"id":"VERIFY","title":"Staging evidence","steps":["Run checks"],"dependencies":[]},
        {"id":"APPROVE","title":"Independent approval","dependencies":["VERIFY"],
        "gate":{"kind":"human_approval","subject_task":"VERIFY","required_approvers":[{"role":"OWNER","count":1}],"quorum":"all","bind_to":"commit_sha"}}
    ]});
    std::fs::create_dir(root.join("release")).unwrap();
    for file in [TARGET, OTHER] {
        std::fs::write(root.join(file), serde_json::to_vec(&graph).unwrap()).unwrap();
    }
    git(root, &["add", TARGET, OTHER]);
    git(root, &["commit", "-qm", "Qualification plans"]);
    graph
}

fn proposal(key: &str) -> Request {
    let mut r = question(key);
    r.scope = "paths".into();
    r.affected_paths = vec![TARGET.into()];
    r.options=serde_json::from_value(json!([{"id":"record","label":"Record observations","consequences":["Record staging observations."],"target_edit":{"source":TARGET,"task_id":"VERIFY","append_step":"Record both observations"}}])).unwrap();
    r.recommended_option_id = Some("record".into());
    r
}

#[test]
fn target_publication_replays_after_commit_and_keeps_exact_plan_and_queue() {
    let (tmp, mut store, plan, _, mut p) = fixture();
    let root = tmp.path();
    let original = setup(root);
    let cursor = crate::prd_queue::Progress {
        entries: crate::prd_queue::validate(root, &[OTHER.into(), "prd.json".into()]).unwrap(),
        next: 1,
        status: "blocked".into(),
        ..Default::default()
    };
    crate::prd_queue::save(root, &cursor).unwrap();
    let source = std::fs::read(root.join("prd.json")).unwrap();
    let untouched = std::fs::read(root.join(OTHER)).unwrap();
    p.human_question_min_risk = Consultation::NeverAsk;
    let d = store
        .submit(&plan, proposal("append"), "agent:A", "agent", &p)
        .unwrap();
    assert_eq!(d.status, "awaiting_publication");
    let binding = &d.publications["record"];
    assert_eq!(binding.previous_steps, vec!["Run checks"]);
    assert!(store
        .context(&store.plan(&plan.id).unwrap(), "A", "before", "fix", &p)
        .is_err());
    // An ambiguous index on the reference blocks Git publication after the SQL commit.
    std::fs::write(root.join(TARGET), b"staged local edit").unwrap();
    git(root, &["add", TARGET]);
    std::fs::write(root.join(TARGET), serde_json::to_vec(&original).unwrap()).unwrap();
    assert!(store.recover_publication(&d.id).is_err());
    assert!(store.decision(&d.id).unwrap().publications["record"]
        .graph_digest
        .is_some());
    let before = git(root, &["rev-list", "--count", "HEAD"]);
    git(root, &["restore", "--staged", TARGET]);
    drop(store);
    let mut store = Store::open(root).unwrap();
    store.recover_publication(&d.id).unwrap();
    store.recover_publication(&d.id).unwrap();
    let accepted = store.decision(&d.id).unwrap();
    assert_eq!(accepted.status, "resolved");
    let sha = accepted.publications["record"]
        .git_commit
        .as_deref()
        .unwrap();
    let graph: serde_json::Value =
        serde_json::from_str(&git(root, &["show", &format!("{sha}:{TARGET}")])).unwrap();
    assert_eq!(
        graph["tasks"][0]["steps"],
        json!(["Run checks", "Record both observations"])
    );
    assert_eq!(graph["tasks"][1], original["tasks"][1]);
    assert_eq!(store.plan(&binding.plan_id).unwrap().graph_version, 2);
    assert_eq!(store.plan(&plan.id).unwrap().graph_version, 1);
    assert_eq!(
        before.parse::<usize>().unwrap() + 1,
        git(root, &["rev-list", "--count", "HEAD"])
            .parse::<usize>()
            .unwrap()
    );
    assert_eq!(std::fs::read(root.join(OTHER)).unwrap(), untouched);
    assert_eq!(std::fs::read(root.join("prd.json")).unwrap(), source);
    assert_eq!(json!(crate::prd_queue::load(root).unwrap()), json!(cursor));
    assert!(store
        .context(&store.plan(&plan.id).unwrap(), "A", "resumed", "fix", &p)
        .unwrap()
        .render()
        .contains(sha));
    store.verify().unwrap();
}

#[test]
fn target_publication_changed_version_requires_current_human_confirmation() {
    let (tmp, mut store, plan, _, mut p) = fixture();
    let root = tmp.path();
    setup(root);
    p.human_question_min_risk = Consultation::NeverAsk;
    let d = store
        .submit(&plan, proposal("qualify"), "agent:A", "agent", &p)
        .unwrap();
    let target = store.plan(&d.publications["record"].plan_id).unwrap();
    let intervening = patch(
        &target,
        "other",
        vec![Operation::UpdateTask {
            task_id: "VERIFY".into(),
            changes: BTreeMap::from([(
                "steps".into(),
                json!(["Run checks", "Another approved step"]),
            )]),
        }],
    );
    store
        .apply_patch(&target.id, &intervening, &Default::default(), "operator")
        .unwrap();
    store.project_selected(root, Some(&target.id)).unwrap();
    store.recover_publication(&d.id).unwrap();
    let review = store.decision(&d.id).unwrap();
    assert_eq!(review.status, "pending_human");
    assert_eq!(review.publications["record"].base_version, 2);
    assert!(review.publications["record"]
        .diff()
        .contains("Another approved step"));
    let mut reg = TaskRegistry::from_value(&plan.graph).unwrap();
    crate::coordinator::decisions::sync(root, Path::new("prd.json"), &mut reg).unwrap();
    assert_eq!(reg.find_task("A").unwrap().state, "blocked");
    assert_ne!(reg.find_task("C").unwrap().state, "blocked");
    store.reevaluate_pending(&plan, &p).unwrap();
    assert!(store.resolve_by_policy(&d.id, &p).is_err());
    assert!(store
        .answer_structured(
            &d.id,
            d.version,
            "publish",
            Some("record".into()),
            "operator",
            false,
            &p
        )
        .is_err());
    let done = store
        .answer_structured(
            &d.id,
            review.version,
            "publish",
            Some("record".into()),
            "operator",
            false,
            &p,
        )
        .unwrap();
    assert_eq!(done.status, "resolved");
    assert!(done.publications["record"].git_commit.is_some());
}

#[test]
fn target_publication_legacy_fix_requires_review_then_resumes_same_assignment() {
    let (tmp, mut store, plan, mut reg, mut p) = fixture();
    setup(tmp.path());
    p.human_question_min_risk = Consultation::NeverAsk;
    let mut request = proposal("historic");
    request.options[0].target_edit = None;
    let mut legacy = request.clone();
    legacy.options[0].consequences =
        vec!["Append to VERIFY.steps: Record both observations".into()];
    assert!(store
        .submit(&plan, legacy.clone(), "agent:A", "agent", &p)
        .unwrap_err()
        .to_string()
        .contains("target_edit"));
    // Load the durable shape written by the previous version, before target
    // bindings existed. Keep the event and materialized decision consistent.
    let mut d = store
        .submit(&plan, request, "agent:A", "agent", &p)
        .unwrap();
    d.request = legacy;
    let tx = store.db.transaction().unwrap();
    tx.execute(
        "UPDATE requests SET payload=?2 WHERE id=?1",
        rusqlite::params![d.id, serde_json::to_string(&d).unwrap()],
    )
    .unwrap();
    super::super::store::event(&tx, &plan.id, "decision.resolved", &d).unwrap();
    tx.commit().unwrap();
    let worker = tmp.path().join(".macc/worktree/worker-01");
    std::fs::create_dir_all(worker.parent().unwrap()).unwrap();
    git(
        tmp.path(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "worker-01",
            worker.to_str().unwrap(),
            "main",
        ],
    );
    let old_head = git(&worker, &["rev-parse", "HEAD"]);
    std::fs::write(worker.join("retained.txt"), "unfinished fix").unwrap();
    let t = reg.find_task_mut("A").unwrap();
    t.ensure_worktree().branch = Some("worker-01".into());
    t.ensure_worktree().worktree_path = Some(worker.to_str().unwrap().into());
    t.state = "blocked".into();
    t.task_runtime.current_phase = Some("fix".into());
    t.task_runtime
        .set_last_error_details("E903", "precondition", "legacy planning precondition");
    t.task_runtime.extra.insert(
        "decision_context".into(),
        json!({"plan_id":plan.id,"phase":"fix"}),
    );
    t.task_runtime.unmet_preconditions = vec![format!(
        "E903: Native release-plan planning context is required to apply decision {} v1 to VERIFY.",
        d.id
    )];
    let root = tmp.path();
    let paths = crate::ProjectPaths::from_root(root);
    let mut config = crate::load_canonical_config(&paths.config_path).unwrap();
    std::fs::write(
        root.join("dependent.json"),
        json!({"tasks":[{"id":"DEP","dependencies":["B"]}]}).to_string(),
    )
    .unwrap();
    std::fs::write(
        root.join("independent.json"),
        json!({"tasks":[{"id":"INDEPENDENT","dependencies":[]}]}).to_string(),
    )
    .unwrap();
    let files = [OTHER, "prd.json", "dependent.json", "independent.json"]
        .map(str::to_owned)
        .to_vec();
    config.automation.coordinator.as_mut().unwrap().prd_files = files.clone();
    config
        .automation
        .supervisor
        .get_or_insert_with(Default::default)
        .auto_restart = true;
    std::fs::write(&paths.config_path, config.to_yaml().unwrap()).unwrap();
    let mut progress = crate::prd_queue::Progress {
        entries: crate::prd_queue::validate(root, &files).unwrap(),
        next: 1,
        status: "blocked".into(),
        ..Default::default()
    };
    crate::prd_queue::save(root, &progress).unwrap();
    reg.find_task_mut("C").unwrap().state = "merged".into();
    crate::coordinator::state::coordinator_state_registry_save(
        root,
        &Default::default(),
        &reg.to_value().unwrap(),
    )
    .unwrap();
    let notices = recover_target_publications(root).unwrap();
    assert!(notices["A"].contains("confirmation"));
    let ticket: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.join(".macc/state/resume-after-decision.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(ticket["decisions"], json!([d.id]));
    assert_eq!(ticket["entry"]["path"], "prd.json");
    let next_prd = progress
        .next_after_wait(root, config.automation.coordinator.as_ref().unwrap())
        .unwrap();
    assert_eq!(
        next_prd.map(|entry| entry.path.as_str()),
        Some("independent.json")
    );
    // The operator may stop the queue while the Inbox is open.
    progress.status = "stopped_by_user".into();
    crate::prd_queue::save(root, &progress).unwrap();
    reg = registry(root).unwrap();
    let next = store.decision(&d.id).unwrap();
    assert_eq!(next.status, "pending_human");
    assert!(next.publications["record"].git_commit.is_none());
    assert_eq!(
        reg.find_task("A").unwrap().task_runtime.extra["decision_wait"],
        d.id
    );
    let accepted = store
        .answer_structured(
            &d.id,
            next.version,
            "Publish exact step",
            Some("record".into()),
            "operator",
            false,
            &p,
        )
        .unwrap();
    assert_eq!(accepted.status, "resolved");
    store.recover_plan_publications(&plan, &mut reg).unwrap();
    crate::coordinator::decisions::sync(tmp.path(), Path::new("prd.json"), &mut reg).unwrap();
    let resumed = reg.find_task("A").unwrap();
    assert_eq!(
        resumed.state, "changes_requested",
        "{:?}",
        resumed.task_runtime.last_error_message
    );
    assert_eq!(resumed.worktree_path(), worker.to_str());
    assert_eq!(git(&worker, &["rev-parse", "HEAD"]), old_head);
    assert_eq!(
        std::fs::read_to_string(worker.join("retained.txt")).unwrap(),
        "unfinished fix"
    );
    assert_eq!(resumed.task_runtime.current_phase.as_deref(), Some("fix"));
    assert_eq!(
        resumed.task_runtime.extra["suspended_fix_review_required"],
        true
    );
}
