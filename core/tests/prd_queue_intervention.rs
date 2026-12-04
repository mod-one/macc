//! Exercise the live engine and the queue handoff without invoking an AI tool.
use macc_core::{
    config::{CanonicalConfig, CoordinatorConfig},
    coordinator::{
        control_plane::CoordinatorLog, decisions, model::TaskRegistry, types::CoordinatorEnvConfig,
    },
    prd_queue, MaccError, Result,
};
use serde_json::json;
use std::{fs, path::Path, process::Command};

struct StopAtIndependentPrd {
    previously_blocked: bool,
}

impl CoordinatorLog for StopAtIndependentPrd {
    fn note(&self, line: String) -> Result<()> {
        if self.previously_blocked && line == "PRD 1/2: staging.json" {
            return Err(MaccError::Validation(
                "Started the known blocked PRD".into(),
            ));
        }
        if line == "PRD 2/2: independent.json" {
            return Err(MaccError::Validation(line));
        }
        Ok(())
    }
}

#[tokio::test]
async fn live_queue_parks_a_shared_intervention_before_starting_the_independent_prd() {
    for mode in [
        decisions::Consultation::High,
        decisions::Consultation::NeverAsk,
    ] {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let graph = json!({"tasks":[{"id":"VERIFY"},{"id":"DELIVER","dependencies":["VERIFY"]}]});
        fs::write(root.join("staging.json"), graph.to_string()).unwrap();
        fs::write(
            root.join("independent.json"),
            r#"{"tasks":[{"id":"NEXT"}]}"#,
        )
        .unwrap();
        fs::write(root.join(".gitignore"), "/.macc/\n").unwrap();
        for args in [
            vec!["init", "-qb", "main"],
            vec!["add", "."],
            vec![
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "Fixture",
            ],
        ] {
            assert!(Command::new("git")
                .current_dir(root)
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        let policy = decisions::Policy {
            enabled: true,
            human_question_min_risk: mode,
            ..Default::default()
        };
        let cfg = CoordinatorConfig {
            prd_files: vec!["staging.json".into(), "independent.json".into()],
            reference_branch: Some("main".into()),
            decisions: Some(policy.clone()),
            ..Default::default()
        };
        let mut canonical = CanonicalConfig::default();
        canonical.automation.coordinator = Some(cfg.clone());
        fs::create_dir_all(root.join(".macc")).unwrap();
        fs::write(root.join(".macc/macc.yaml"), canonical.to_yaml().unwrap()).unwrap();
        let paths = macc_core::ProjectPaths::from_root(root);
        let mut setup = macc_core::plan::ActionPlan::new();
        setup.o2_activation = macc_core::o2::activation::preview(root).unwrap();
        setup.preparation = macc_core::service::preparation::preview(&paths).unwrap();
        macc_core::apply_plan(&paths, &mut setup, false).unwrap();
        let mut store = decisions::Store::open(root).unwrap();
        let plan = store
            .ensure_plan(
                root,
                Path::new("staging.json"),
                "main",
                &TaskRegistry::from_value(&graph).unwrap(),
            )
            .unwrap();
        let request = serde_json::from_value(json!({
            "idempotency_key":"staging","task_id":"VERIFY","kind":"intervention","risk":"high",
            "question":"Provide staging?", "investigated":["Checked host"],"recommendation":"Provide staging",
            "impact":{"evidence":["No staging configured"]},
            "intervention":{"action":"Connect staging","inaccessible_reason":"No access","expected_result":"Endpoint available"}
        })).unwrap();
        let decision = store
            .submit(&plan, request, "agent:VERIFY", "agent", &policy)
            .unwrap();
        let logger = StopAtIndependentPrd {
            previously_blocked: mode == decisions::Consultation::NeverAsk,
        };
        if logger.previously_blocked {
            let progress = prd_queue::Progress {
                entries: prd_queue::validate(root, &cfg.prd_files).unwrap(),
                status: "blocked".into(),
                ..Default::default()
            };
            prd_queue::save(root, &progress).unwrap();
            let mut registry = TaskRegistry::from_value(&graph).unwrap();
            registry
                .extra
                .insert("decision_plan_id".into(), json!(plan.id));
            for task in &mut registry.tasks {
                task.state = "blocked".into();
                decisions::pending_for_task(root, &task.id)
                    .unwrap()
                    .unwrap()
                    .apply(&mut task.task_runtime);
            }
            macc_core::coordinator::state::coordinator_state_registry_save(
                root,
                &Default::default(),
                &registry.to_value().unwrap(),
            )
            .unwrap();
        }
        let env = CoordinatorEnvConfig {
            timeout_seconds: Some(20),
            ..Default::default()
        };
        let stopped = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            prd_queue::run(root, &canonical, &cfg, &env, Some(&logger)),
        )
        .await
        .expect("an external wait must yield to the independent PRD");
        assert!(
            matches!(stopped, Err(MaccError::Validation(ref line)) if line == "PRD 2/2: independent.json"),
            "{stopped:?}"
        );
        let progress = prd_queue::load(root).unwrap();
        assert_eq!(progress.next, 1);
        assert_eq!(progress.completed_count(), 0);
        let mut retained = progress.retained_prds();
        let (entry, ids) = retained.next().unwrap();
        assert_eq!(entry.path, "staging.json");
        assert!(ids.iter().any(|id| id == "VERIFY") && ids.iter().any(|id| id == "DELIVER"));
        assert_eq!(
            store.decision(&decision.id).unwrap().status,
            decision.status
        );
    }
}
