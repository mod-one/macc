use super::*;

fn multiple_project() -> (Project, Proposal) {
    let project = Project::new();
    let mut second = project.proposal.clone();
    second.criterion = "Candidate passes independent device verification".into();
    second.verifier.as_mut().unwrap().source = Source::JsonFile {
        path: "reports/device.json".into(),
    };
    let graph = json!({"tasks":[{
        "id":"CI", "preconditions":[project.proposal.criterion, second.criterion]
    }, {"id":"OTHER", "state":"blocked"}]});
    fs::write(project.root().join("prd.json"), graph.to_string()).unwrap();
    let mut registry = TaskRegistry::from_value(&graph).unwrap();
    let task = &mut registry.tasks[0];
    task.state = "blocked".into();
    task.task_runtime.last_error_code = Some("E903".into());
    task.task_runtime.last_error_origin = Some("precondition".into());
    task.task_runtime.unmet_preconditions =
        vec![project.proposal.criterion.clone(), second.criterion.clone()];
    state::coordinator_state_registry_save(
        project.root(),
        &Default::default(),
        &registry.to_value().unwrap(),
    )
    .unwrap();
    (project, second)
}

#[test]
fn all_conditions_must_pass_and_identical_proposals_are_deduplicated() {
    let (project, second) = multiple_project();
    let snapshot = DiagnosisSnapshot::capture(project.root(), None, &project.tasks());
    let ids = snapshot
        .register(
            project.root(),
            None,
            &[project.proposal.clone(), second, project.proposal.clone()],
        )
        .unwrap();
    assert_eq!(ids[0], ids[2]);
    assert_ne!(ids[0], ids[1]);
    assert_eq!(project.tasks()[0].task_runtime.resume_checks.len(), 2);
    project.report(&crate::git::head_commit(project.root()).unwrap());
    let waiting = project.replay();
    assert_eq!(waiting.state, "blocked");
    assert_eq!(
        waiting.task_runtime.resume_checks[0]
            .last
            .as_ref()
            .unwrap()
            .status,
        Status::Ready
    );
    assert_eq!(
        waiting.task_runtime.resume_checks[1]
            .last
            .as_ref()
            .unwrap()
            .status,
        Status::Waiting
    );
    assert_eq!(
        waiting.task_runtime.last_error_code.as_deref(),
        Some("E903")
    );
    assert_eq!(
        waiting_checks(project.root(), &project.root().join("prd.json"), &waiting)
            .unwrap()
            .len(),
        2
    );
    fs::copy(
        project.root().join("reports/ci.json"),
        project.root().join("reports/device.json"),
    )
    .unwrap();
    // A previous success is not a lasting waiver: re-observe both sources.
    project.report("old-candidate");
    let stale = project.replay();
    assert_eq!(stale.state, "blocked");
    assert_eq!(
        stale.task_runtime.resume_checks[0]
            .last
            .as_ref()
            .unwrap()
            .status,
        Status::Waiting
    );
    project.report(&crate::git::head_commit(project.root()).unwrap());
    let ready = project.replay();
    assert_eq!(ready.state, "todo");
    assert!(ready
        .task_runtime
        .resume_checks
        .iter()
        .all(|r| r.last.as_ref().unwrap().status == Status::Ready));
    assert_eq!(project.tasks()[1].state, "blocked");
}

#[test]
fn invalid_or_incomplete_batch_publishes_neither_packets_nor_references() {
    let (project, second) = multiple_project();
    let snapshot = DiagnosisSnapshot::capture(project.root(), None, &project.tasks());
    let before =
        state::coordinator_state_registry_load(project.root(), &Default::default()).unwrap();
    let error = snapshot
        .register(project.root(), None, &[project.proposal.clone()])
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("Incomplete prerequisite coverage"));
    let mut invalid = second;
    invalid.verifier.as_mut().unwrap().source = Source::TextFile {
        path: "../outside".into(),
    };
    assert!(snapshot
        .register(project.root(), None, &[project.proposal.clone(), invalid])
        .is_err());
    let mut invalid_script = project.proposal.clone();
    invalid_script.verifier.as_mut().unwrap().script = "ATTACH ':memory:' AS other".into();
    assert!(snapshot
        .register(
            project.root(),
            None,
            &[project.proposal.clone(), invalid_script]
        )
        .is_err());
    assert_eq!(
        state::coordinator_state_registry_load(project.root(), &Default::default()).unwrap(),
        before
    );
    assert!(!project.root().join(".macc/state/resume-checks").exists());
}

#[test]
fn coverage_requires_the_native_wait_even_when_an_independent_condition_is_ready() {
    let (project, second) = multiple_project();
    let mut task = project.tasks().remove(0);
    task.task_runtime
        .extra
        .insert("decision_wait".into(), json!("current-decision"));
    assert!(binding::coverage(&task, &[&project.proposal, &second]).is_err());
    let mut bound = second.clone();
    bound.decision = Some(crate::coordinator::decisions::DecisionRef {
        id: "current-decision".into(),
        version: 3,
    });
    assert!(binding::coverage(&task, &[&project.proposal, &bound]).is_ok());
    bound.decision.as_mut().unwrap().id = "unrelated-decision".into();
    assert!(binding::coverage(&task, &[&project.proposal, &bound]).is_err());
}

#[test]
fn legacy_partial_check_cannot_release_a_task_with_multiple_prerequisites() {
    let (project, second) = multiple_project();
    DiagnosisSnapshot::capture(project.root(), None, &project.tasks())
        .register(project.root(), None, &[project.proposal.clone(), second])
        .unwrap();
    let mut registry =
        state::coordinator_state_registry_load(project.root(), &Default::default()).unwrap();
    let rt = registry["tasks"][0]["task_runtime"]
        .as_object_mut()
        .unwrap();
    let refs = rt.remove("resume_checks").unwrap();
    rt.insert("resume_check".into(), refs[0].clone());
    state::coordinator_state_registry_save(project.root(), &Default::default(), &registry).unwrap();
    project.report(&crate::git::head_commit(project.root()).unwrap());
    let task = project.replay();
    assert_eq!(task.state, "blocked");
    assert_eq!(outcome(&task).status, Status::Error);
    assert!(outcome(&task)
        .detail
        .contains("Incomplete prerequisite coverage"));
}

#[test]
fn ready_observation_cannot_substitute_for_human_approval() {
    let (project, mut second) = multiple_project();
    second.category = Category::HumanApproval;
    second.verifier = None;
    DiagnosisSnapshot::capture(project.root(), None, &project.tasks())
        .register(project.root(), None, &[project.proposal.clone(), second])
        .unwrap();
    project.report(&crate::git::head_commit(project.root()).unwrap());
    let task = project.replay();
    assert_eq!(task.state, "blocked");
    assert_eq!(outcome(&task).status, Status::Ready);
    assert!(task.task_runtime.resume_checks[1].checked_at.is_none());
    assert!(task.task_runtime.approval.is_none());
    assert!(task.task_runtime.external_block_resolution.is_none());
    assert!(waiting_checks(project.root(), &project.root().join("prd.json"), &task).is_none());
}

#[test]
fn legacy_singular_reference_reads_but_new_writes_are_plural() {
    let project = Project::new();
    project.install();
    let mut value = serde_json::to_value(&project.tasks()[0]).unwrap();
    let rt = value["task_runtime"].as_object_mut().unwrap();
    let refs = rt.remove("resume_checks").unwrap();
    rt.insert("resume_check".into(), refs[0].clone());
    let task: Task = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(task.task_runtime.resume_checks.len(), 1);
    let serialized = serde_json::to_value(task).unwrap();
    assert!(serialized["task_runtime"].get("resume_check").is_none());
    assert_eq!(serialized["task_runtime"]["resume_checks"], refs);
    value["task_runtime"]["resume_check"] = Value::Null;
    assert!(serde_json::from_value::<Task>(value.clone())
        .unwrap()
        .task_runtime
        .resume_checks
        .is_empty());
    value["task_runtime"]["resume_checks"] = refs;
    assert!(
        serde_json::from_value::<Task>(value).is_err(),
        "ambiguous legacy/new fields must fail closed"
    );
}
