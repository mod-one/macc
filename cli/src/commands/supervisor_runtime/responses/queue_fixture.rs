use super::*;
use macc_core::coordinator::error_normalizer::{
    CanonicalClass, ErrorNormalizer, NormalizerRegistration, ToolError,
};

// Exercise the real normalization/registry seam without coupling a CLI fixture
// to any concrete adapter or provider-specific error wording.
struct FakeNormalizer;

impl ErrorNormalizer for FakeNormalizer {
    fn normalize(&self, exit_code: i32, stderr: &str, _stdout: &str) -> Option<ToolError> {
        if exit_code != 0 && stderr.trim() == "FAKE_MODEL_REJECTED" {
            return Some(ToolError {
                provider: "fake".into(),
                canonical_class: CanonicalClass::ModelUnavailable,
                error_code: "E203".into(),
                raw_message: stderr.trim().into(),
                ..Default::default()
            });
        }
        (exit_code != 0 && stderr.trim() == "FAKE_QUOTA_WAIT").then(|| ToolError {
            provider: "fake".into(),
            canonical_class: CanonicalClass::QuotaExhausted,
            error_code: "E602".into(),
            retry_after_seconds: Some(90),
            raw_message: stderr.into(),
            ..Default::default()
        })
    }
}

inventory::submit! {
    NormalizerRegistration {
        tool_id: "fake",
        factory: || Box::new(FakeNormalizer),
    }
}

pub(super) const MESSAGE: &str =
    "Use the existing environment.\nReport verification as deferred, not passed.";
pub(super) const CRITERION: &str = "Verify the supported Windows environment";

pub(super) struct Queue {
    pub fixture: Fixture,
    pub paths: ProjectPaths,
    pub plan: dm::Plan,
}

impl Queue {
    pub fn new() -> Self {
        let mut fixture = Fixture::new(&proposal("__ACK__").to_string(), "", 5);
        let paths = ProjectPaths::from_root(fixture.project.path());
        let config = fixture
            .canonical
            .automation
            .coordinator
            .get_or_insert_with(Default::default);
        config.prd_file = Some("prd.json".into());
        config.reference_branch = Some("main".into());
        config.decisions = Some(dm::Policy {
            enabled: true,
            ..Default::default()
        });
        fixture.canonical.automation.supervisor = Some(SupervisorConfig {
            intervention_timeout_seconds: 5,
            ..Default::default()
        });
        fs::write(&paths.config_path, fixture.canonical.to_yaml().unwrap()).unwrap();
        let graph = json!({"tasks":[{"id":"A","title":"Implementation","dependencies":[],"acceptance_criteria":[CRITERION]}]});
        fs::write(paths.root.join("prd.json"), graph.to_string()).unwrap();
        macc_core::git::run_git_output_mapped(&paths.root, &["add", "prd.json"], "fixture")
            .unwrap();
        assert!(macc_core::git::run_git_output_mapped(
            &paths.root,
            &["commit", "-qm", "plan"],
            "fixture"
        )
        .unwrap()
        .status
        .success());
        let reg = macc_core::coordinator::model::TaskRegistry::from_value(&graph).unwrap();
        macc_core::coordinator::state::coordinator_state_registry_save(
            &paths.root,
            &Default::default(),
            &graph,
        )
        .unwrap();
        let mut store = Store::open(&paths.root).unwrap();
        let plan = store
            .ensure_plan(&paths.root, Path::new("prd.json"), "main", &reg)
            .unwrap();
        let received = paths.root.join(".macc/received-prompt.txt");
        fs::write(
            paths.root.join(".macc/fake.sh"),
            format!(
                r#"#!/bin/sh
cat > '{}'
ack=$(sed -n 's/.*}},"digest":"\([^"]*\)","payload":.*/\1/p' '{}')
test -n "$ack" || exit 3
sed "s/__ACK__/$ack/g" '{}' > .macc/supervisor-response.json
"#,
                received.display(),
                received.display(),
                paths.root.join(".macc/answer.json").display()
            ),
        )
        .unwrap();
        Self {
            fixture,
            paths,
            plan,
        }
    }

    pub fn save_config(&self) {
        fs::write(
            &self.paths.config_path,
            self.fixture.canonical.to_yaml().unwrap(),
        )
        .unwrap();
    }

    pub fn enqueue(&self) -> dm::SupervisedResponse {
        self.enqueue_scope(dm::InstructionScope::Task)
    }

    pub fn enqueue_scope(&self, instruction_scope: dm::InstructionScope) -> dm::SupervisedResponse {
        let mut store = Store::open(&self.paths.root).unwrap();
        let policy = dm::policy(&self.paths.root).unwrap();
        let request = serde_json::from_value(json!({"idempotency_key":"instruction","task_id":"A","question":"Which environment should be used?","risk":"high","investigated":["Read the environment requirement"],"recommendation":"Retain independent verification"})).unwrap();
        let d = store
            .submit(&self.plan, request, "worker", "agent", &policy)
            .unwrap();
        let answer = store
            .answer_details(
                &d.id,
                d.version,
                &dm::AnswerInput {
                    instruction_scope,
                    text: MESSAGE.into(),
                    ..Default::default()
                },
                "Human",
                &policy,
            )
            .unwrap();
        assert_eq!(answer.status, "awaiting_supervisor");
        self.job()
    }

    pub fn answer(&self, answer: &serde_json::Value) {
        fs::write(
            self.paths.root.join(".macc/answer.json"),
            answer.to_string(),
        )
        .unwrap();
    }

    pub fn job(&self) -> dm::SupervisedResponse {
        Store::open(&self.paths.root)
            .unwrap()
            .supervisor_responses()
            .unwrap()
            .remove(0)
    }

    pub fn received(&self) -> std::path::PathBuf {
        self.paths.root.join(".macc/received-prompt.txt")
    }

    pub fn logs(&self) -> std::path::PathBuf {
        self.paths
            .root
            .join(".macc/log/supervisor/responses")
            .join(super::super::super::super::report::slug(&self.job().id))
    }

    pub fn attempt_dir(&self) -> std::path::PathBuf {
        fs::read_dir(self.logs())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
    }
}
