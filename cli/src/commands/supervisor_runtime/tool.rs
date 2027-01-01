//! ToolSpec-based, bounded AI execution with durable stdout/stderr.
use macc_core::config::CanonicalConfig;
use macc_core::supervisor::SupervisorConfig;
use macc_core::tool::{ToolPerformerSpec, ToolSpecLoader};
use macc_core::{MaccError, Result};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

pub struct Agent {
    root: std::path::PathBuf,
    config: SupervisorConfig,
    pub id: String,
    performer: ToolPerformerSpec,
    pub(super) model: String,
    pub(super) effort: String,
    timeout: Duration,
}
impl Agent {
    /// Tools the supervisor may use, in order: its configured tool, the
    /// coordinator tool, then the project's other enabled tools (fallbacks).
    pub fn candidates(canonical: &CanonicalConfig, config: &SupervisorConfig) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        let coordinator = canonical
            .automation
            .coordinator
            .as_ref()
            .and_then(|c| c.coordinator_tool.clone());
        let fallback = canonical.tools.enabled.iter().filter(|id| {
            canonical
                .automation
                .coordinator
                .as_ref()
                .and_then(|cfg| cfg.max_parallel_per_tool.get(*id))
                != Some(&0)
        });
        for id in config
            .tool
            .iter()
            .cloned()
            .chain(coordinator)
            .chain(fallback.cloned())
        {
            if !id.is_empty() && !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    pub fn resolve(
        root: &Path,
        canonical: &CanonicalConfig,
        config: &SupervisorConfig,
    ) -> Result<Self> {
        let id = Self::candidates(canonical, config)
            .into_iter()
            .next()
            .ok_or_else(|| {
                MaccError::Validation("Supervisor requires an enabled AI tool".into())
            })?;
        Self::resolve_as(root, canonical, config, &id)
    }

    /// Resolve a specific tool. The supervisor's model/effort settings belong
    /// to its primary tool; a fallback uses its own configured defaults.
    pub fn resolve_as(
        root: &Path,
        canonical: &CanonicalConfig,
        config: &SupervisorConfig,
        id: &str,
    ) -> Result<Self> {
        let primary = Self::candidates(canonical, config)
            .first()
            .map(String::as_str)
            == Some(id);
        let mut config = config.clone();
        if !primary {
            config.model = None;
            config.effort = None;
        }
        let config = &config;
        let id = id.to_string();
        let (specs, _) = ToolSpecLoader::new(ToolSpecLoader::default_search_paths(root))
            .load_all_with_embedded();
        let spec = specs.into_iter().find(|s| s.id == id).ok_or_else(|| {
            MaccError::Validation(format!("Supervisor tool '{id}' has no ToolSpec"))
        })?;
        let canonical_value =
            serde_json::to_value(canonical).map_err(|e| MaccError::Validation(e.to_string()))?;
        let setting = |field: Option<&macc_core::tool::spec::FieldSpec>| -> Option<String> {
            let field = field?;
            field
                .pointer
                .as_deref()
                .and_then(|p| canonical_value.pointer(p))
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .or_else(|| {
                    canonical
                        .tools
                        .config
                        .get(&id)
                        .and_then(|v| v.get(&field.id))
                        .and_then(|v| v.as_str())
                        .map(str::to_owned)
                })
                .or_else(|| {
                    field
                        .default
                        .as_ref()
                        .and_then(|v| v.as_str())
                        .map(str::to_owned)
                })
        };
        let model = config
            .model
            .clone()
            .or_else(|| setting(spec.fields.iter().find(|f| f.id == "model")))
            .unwrap_or_default();
        let model = macc_core::tool::canonical_model(&id, model);
        let effort_key = spec
            .performer
            .as_ref()
            .and_then(|p| p.effort_config.as_ref())
            .map(|c| c.key.as_str());
        let effort_field = effort_key
            .and_then(|key| spec.fields.iter().find(|f| f.id == key))
            .or_else(|| {
                spec.fields
                    .iter()
                    .find(|f| f.id.to_ascii_lowercase().contains("effort"))
            });
        let effort = config
            .effort
            .clone()
            .or_else(|| setting(effort_field))
            .unwrap_or_default();
        let performer = spec.performer.ok_or_else(|| {
            MaccError::Validation(format!("Supervisor tool '{id}' has no performer"))
        })?;
        Ok(Self {
            root: root.into(),
            config: config.clone(),
            id,
            performer,
            model,
            effort,
            timeout: Duration::from_secs(config.intervention_timeout_seconds.max(1)),
        })
    }
    pub(super) fn verify(&self) -> Result<macc_core::service::preparation::runtime::Verification> {
        macc_core::service::preparation::runtime::verify(
            &macc_core::ProjectPaths::from_root(&self.root),
            &self.id,
            &self.performer,
            &self.model,
        )
    }

    /// Materialize file-only settings before read-only phase snapshots are taken.
    pub(super) fn prepare_settings(&self, cwd: &Path) -> Result<()> {
        for (placeholder, spec, value) in [
            ("{model}", &self.performer.model_config, &self.model),
            ("{effort}", &self.performer.effort_config, &self.effort),
        ] {
            if let Some(spec) = spec {
                if !self
                    .performer
                    .args
                    .iter()
                    .any(|arg| arg.contains(placeholder))
                {
                    macc_core::supervisor::tool_settings::write(cwd, spec, value)?;
                }
            }
        }
        Ok(())
    }
    pub async fn run(&self, cwd: &Path, prompt: &str, log_dir: &Path, phase: &str) -> Result<()> {
        std::fs::create_dir_all(log_dir).map_err(|e| io(log_dir, e))?;
        std::fs::write(log_dir.join(format!("{phase}-prompt.txt")), prompt)
            .map_err(|e| io(log_dir, e))?;
        let mut cmd = tokio::process::Command::new(&self.performer.command);
        cmd.env_remove("MACC_WEB_ACCESS_TOKEN");
        cmd.args(render_args(
            &self.performer.args,
            &self.model,
            &self.effort,
        )?)
        .current_dir(cwd)
        .env("MACC_INTERNAL_INVOCATION", "1")
        .kill_on_drop(true)
        .stdout(Stdio::from(
            std::fs::File::create(log_dir.join(format!("{phase}-stdout.log")))
                .map_err(|e| io(log_dir, e))?,
        ))
        .stderr(Stdio::from(
            std::fs::File::create(log_dir.join(format!("{phase}-stderr.log")))
                .map_err(|e| io(log_dir, e))?,
        ));
        if self.performer.effort_config.is_none() && !self.effort.is_empty() {
            if let Some(flag) = &self.performer.effort_flag {
                cmd.arg(flag).arg(&self.effort);
            }
        }
        let mode = self
            .performer
            .prompt
            .as_ref()
            .map(|p| p.mode.as_str())
            .unwrap_or("stdin");
        match mode {
            "arg" => {
                if let Some(arg) = self.performer.prompt.as_ref().and_then(|p| p.arg.as_ref()) {
                    cmd.arg(arg);
                }
                let file = std::fs::canonicalize(log_dir.join(format!("{phase}-prompt.txt")))
                    .map_err(|e| io(log_dir, e))?;
                cmd.arg(super::prompt::argument(prompt, &file));
                cmd.stdin(Stdio::null());
            }
            "stdin" => {
                cmd.stdin(Stdio::piped());
            }
            other => {
                return Err(MaccError::Validation(format!(
                    "Unsupported supervisor prompt mode '{other}'"
                )))
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.as_std_mut().process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| io(cwd, e))?;
        let _group = ProcessGroup(child.id());
        let started = std::time::Instant::now();
        let agent_pid = child.id();
        super::activity::record(
            &self.root,
            &self.config,
            log_dir,
            phase,
            agent_pid,
            0,
            "spawned",
        )?;
        let execution = async {
            let run = async {
                if let Some(mut stdin) = child.stdin.take() {
                    stdin
                        .write_all(prompt.as_bytes())
                        .await
                        .map_err(|e| io(cwd, e))?;
                    stdin.shutdown().await.map_err(|e| io(cwd, e))?;
                }
                // Only a successful spawn with argv, or a completed stdin write,
                // establishes delivery. It is not acknowledgement or successful work.
                super::activity::record(
                    &self.root,
                    &self.config,
                    log_dir,
                    phase,
                    agent_pid,
                    started.elapsed().as_secs(),
                    "prompt_delivered",
                )?;
                child.wait().await.map_err(|e| io(cwd, e))
            };
            tokio::pin!(run);
            let period = Duration::from_secs(2);
            let mut interval =
                tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let status = loop {
                tokio::select! {
                    biased;
                    result=&mut run=>break result?,
                    _=interval.tick()=>super::activity::record(&self.root,&self.config,log_dir,phase,agent_pid,started.elapsed().as_secs(),"running")?,
                }
            };
            super::activity::record(
                &self.root,
                &self.config,
                log_dir,
                phase,
                agent_pid,
                started.elapsed().as_secs(),
                if status.success() { "exited" } else { "failed" },
            )?;
            if !status.success() {
                let stderr = std::fs::read_to_string(log_dir.join(format!("{phase}-stderr.log")))
                    .unwrap_or_default();
                let stdout = std::fs::read_to_string(log_dir.join(format!("{phase}-stdout.log")))
                    .unwrap_or_default();
                if let Some(error) =
                    macc_core::coordinator::error_normalizer::NormalizerRegistry::from_inventory()
                        .get(&self.id)
                        .and_then(|normalizer| {
                            normalizer.normalize(status.code().unwrap_or(1), &stderr, &stdout)
                        })
                {
                    super::report::write_json(
                        &log_dir.join("tool-error.json"),
                        &serde_json::to_value(&error)
                            .map_err(|e| MaccError::Validation(e.to_string()))?,
                    )?;
                    if error.retryable
                        || matches!(error.error_code.as_str(), "E201" | "E203" | "E601" | "E602")
                    {
                        return Err(MaccError::Coordinator {
                            code: macc_core::coordinator::error_normalizer::canonical_to_error_code(
                                &error.canonical_class,
                            ),
                            message: format!(
                                "Supervisor {} {phase} failed: {}; see {}",
                                self.id,
                                macc_core::save::redact_secrets_in_text(&error.raw_message),
                                log_dir.display()
                            ),
                        });
                    }
                }
                return Err(MaccError::Validation(format!(
                    "Supervisor {} {phase} failed ({status}); see {}",
                    self.id,
                    log_dir.display()
                )));
            }
            Ok(())
        };
        let outcome = tokio::time::timeout(self.timeout, execution).await;
        if outcome.is_err() {
            super::activity::record(
                &self.root,
                &self.config,
                log_dir,
                phase,
                agent_pid,
                started.elapsed().as_secs(),
                "timed_out",
            )?;
        } else if matches!(&outcome, Ok(Err(_))) {
            super::activity::record(
                &self.root,
                &self.config,
                log_dir,
                phase,
                agent_pid,
                started.elapsed().as_secs(),
                "failed",
            )?;
        }
        outcome.map_err(|_| MaccError::Coordinator {
            code: "E101",
            message: format!("Supervisor {phase} timed out; see {}", log_dir.display()),
        })?
    }
}
pub(super) struct ProcessGroup(pub(super) Option<u32>);
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0 {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}
fn io(path: &Path, source: std::io::Error) -> MaccError {
    MaccError::Io {
        path: path.display().to_string(),
        action: "supervisor AI execution".into(),
        source,
    }
}
pub fn render_args(args: &[String], model: &str, effort: &str) -> Result<Vec<String>> {
    macc_core::tool::render_performer_args(args, model, effort)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_model_and_effort_pointers_are_inherited_and_overridden() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".macc/tools.d");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("fake.tool.yaml"),
            r#"api_version: v1
id: fake
display_name: Fake
fields:
  - id: model
    label: Model
    kind: {type: text}
    pointer: /tools/config/fake/model/name
    default: fallback
  - id: effortLevel
    label: Effort
    kind: {type: text}
    pointer: /tools/config/fake/effortLevel
    default: medium
performer:
  command: unused
  runner: unused
  args: []
  prompt: {mode: arg}
"#,
        )
        .unwrap();
        let mut canonical = CanonicalConfig::default();
        canonical.tools.enabled = vec!["fake".into()];
        canonical.tools.config.insert(
            "fake".into(),
            serde_json::json!({"model":{"name":"nested-model"},"effortLevel":"high"}),
        );
        let mut config = SupervisorConfig::default();
        let agent = Agent::resolve(temp.path(), &canonical, &config).unwrap();
        assert_eq!(agent.model, "nested-model");
        assert_eq!(agent.effort, "high");
        config.model = Some("override".into());
        config.effort = Some("low".into());
        let agent = Agent::resolve(temp.path(), &canonical, &config).unwrap();
        assert_eq!(
            (agent.model.as_str(), agent.effort.as_str()),
            ("override", "low")
        );
    }
    #[test]
    fn argument_overrides_do_not_create_project_settings() {
        let temp = tempfile::tempdir().unwrap();
        let mut canonical = CanonicalConfig::default();
        canonical.tools.enabled = vec!["codex".into()];
        let config = SupervisorConfig {
            tool: Some("codex".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        let agent = Agent::resolve(temp.path(), &canonical, &config).unwrap();
        let setting = temp
            .path()
            .join(&agent.performer.effort_config.as_ref().unwrap().path);
        agent.prepare_settings(temp.path()).unwrap();
        assert!(!setting.exists());
        std::fs::create_dir_all(setting.parent().unwrap()).unwrap();
        std::fs::write(&setting, b"# personal").unwrap();
        agent.prepare_settings(temp.path()).unwrap();
        assert_eq!(std::fs::read(setting).unwrap(), b"# personal");
    }

    #[test]
    fn codex_arguments_preserve_exec_yolo_and_effort() {
        let args = [
            "--model",
            "{model}",
            "-c",
            "model_reasoning_effort=\"{effort}\"",
            "--yolo",
            "exec",
        ]
        .map(str::to_owned);
        assert_eq!(
            render_args(&args, "model-test", "high").unwrap(),
            vec![
                "--model",
                "model-test",
                "-c",
                "model_reasoning_effort=\"high\"",
                "--yolo",
                "exec"
            ]
        );
        assert_eq!(render_args(&args, "", "").unwrap(), vec!["--yolo", "exec"]);
    }
    #[tokio::test]
    async fn agy_receives_supervisor_model_as_argument() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let capture = temp.path().join("argv.txt");
        let fake = temp.path().join("fake-agy.sh");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
                capture.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = SupervisorConfig {
            tool: Some("agy".into()),
            model: Some("Gemini 4 Neon (Low)".into()),
            ..Default::default()
        };
        let mut agent = Agent::resolve(temp.path(), &CanonicalConfig::default(), &config).unwrap();
        assert!(agent.performer.model_config.is_none());
        agent.performer.command = fake.display().to_string();
        agent.timeout = Duration::from_secs(10);
        agent
            .run(temp.path(), "hello", &temp.path().join("log"), "t")
            .await
            .unwrap();
        let argv = std::fs::read_to_string(&capture).unwrap();
        let argv: Vec<&str> = argv.lines().collect();
        let pos = argv.iter().position(|a| *a == "--model").unwrap();
        assert_eq!(argv[pos + 1], "Gemini Neon (Low)");
        assert!(!temp.path().join(".agents/settings.json").exists());
    }
}
