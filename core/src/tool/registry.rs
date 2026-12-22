use crate::plan::ActionPlan;
use crate::resolve::PlanningContext;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectContextSection {
    pub heading: String,
    pub content: String,
}

pub static AGENTS_MD_ORCHESTRATOR: std::sync::OnceLock<
    fn(&crate::resolve::ResolvedConfig, &[ProjectContextSection]) -> String,
> = std::sync::OnceLock::new();

/// Trait that all tool adapters must implement.
/// The output of `ToolAdapter::build_skill_invocation` — a ready-to-run subprocess spec.
/// Adapters fill in whichever fields their strategy requires.
#[derive(Debug, Clone)]
pub struct SkillInvocation {
    /// Executable name or path.
    pub program: String,
    /// Arguments to pass.
    pub args: Vec<String>,
    /// Working directory for the process.
    pub cwd: std::path::PathBuf,
    /// Optional stdin content (for `supports_prompt_stdin` adapters).
    pub stdin_content: Option<String>,
    /// Human-readable description of what will be invoked (shown in --dry-run).
    pub description: String,
}

pub trait ToolAdapter: Send + Sync {
    /// Native lifecycle integration; unsupported adapters keep internal processors only.
    fn native_output_hook(&self) -> Option<crate::hooks::native::Spec> {
        None
    }
    /// Unique identifier for the tool.
    fn id(&self) -> String;
    /// Translate a renamed model without changing the project's stored settings.
    fn canonical_model(&self, model: String) -> String {
        model
    }

    /// Project directory used for copied catalog skills.
    fn skill_install_directory(&self) -> String {
        format!(".{}/skills", self.id())
    }

    /// Produces an ActionPlan based on the resolved configuration.
    fn plan(&self, ctx: &PlanningContext) -> crate::Result<ActionPlan>;

    /// Returns context file section fragments (e.g. for AGENTS.md).
    fn context_file_sections(
        &self,
        _ctx: &PlanningContext,
    ) -> crate::Result<Vec<ProjectContextSection>> {
        Ok(Vec::new())
    }

    /// Returns the path (relative to project root) of the primary context file this adapter
    /// writes. Used by the web preview renderer to locate the rendered file inside the plan
    /// without knowing the tool name.
    fn context_file_target(&self) -> Option<String> {
        None
    }

    /// Native tools sharing a target are rendered together exactly once.
    fn context_file_targets(&self, ctx: &PlanningContext) -> crate::Result<Vec<String>> {
        match self.context_file_target() {
            Some(default) => crate::project_context::targets(ctx, &self.id(), &default),
            None => Ok(Vec::new()),
        }
    }
    fn context_reference_files(&self) -> Vec<String> {
        Vec::new()
    }

    /// Returns a human-readable fallback string displayed in the standards preview when the
    /// primary context file is not present in the generated plan.
    fn context_file_fallback(&self) -> Option<String> {
        None
    }

    /// Return a verified adapter transform, or None to use coordinator output reduction.
    /// This applies to captured tool output, never provider completion/usage streams.
    fn transform_tool_output(
        &self,
        _output: &crate::context::pipeline::ToolOutput<'_>,
    ) -> crate::Result<Option<String>> {
        Ok(None)
    }

    // ── Spec §3.6: Skill execution capabilities ──────────────────────────────

    /// Whether this adapter can directly run a named skill (Strategy A).
    fn supports_skill_run(&self) -> bool {
        false
    }

    /// Whether this adapter accepts a full prompt via stdin (Strategy C).
    fn supports_prompt_stdin(&self) -> bool {
        false
    }

    /// Whether this adapter can install skill files into its skill directory.
    fn supports_skill_install(&self) -> bool {
        false
    }

    /// Whether this adapter supports resuming an existing session.
    fn supports_session_resume(&self) -> bool {
        false
    }

    /// Build a concrete subprocess invocation for this skill.
    ///
    /// Called by `SkillRunner` when `supports_skill_run()` or `supports_prompt_stdin()` is true.
    /// The default implementation returns an error so adapters that don't support skill
    /// execution fail loudly rather than silently.
    fn build_skill_invocation(
        &self,
        skill: &crate::skills_runner::SkillDefinition,
        _request: &crate::skills_runner::SkillRunRequest,
    ) -> crate::Result<SkillInvocation> {
        Err(crate::MaccError::Validation(format!(
            "Adapter '{}' does not support skill execution (skill '{}'). \
             Override build_skill_invocation() in the adapter.",
            self.id(),
            skill.id,
        )))
    }
}

/// A registration entry for a tool adapter, used by the `inventory` crate.
pub struct AdapterRegistration {
    pub factory: fn() -> Arc<dyn ToolAdapter>,
}

inventory::collect!(AdapterRegistration);

/// Apply the same adapter aliases to direct invocations, workers and live labels.
pub fn canonical_model(tool: &str, model: String) -> String {
    static REGISTRY: std::sync::OnceLock<ToolRegistry> = std::sync::OnceLock::new();
    match REGISTRY
        .get_or_init(ToolRegistry::from_inventory)
        .adapters
        .get(tool)
    {
        Some(adapter) => adapter.canonical_model(model),
        None => model,
    }
}

/// A registry that holds and manages tool adapters.
pub struct ToolRegistry {
    adapters: HashMap<String, Arc<dyn ToolAdapter>>,
}

impl ToolRegistry {
    /// Creates a new, empty registry.
    pub fn new() -> Self {
        Self {
            adapters: HashMap::new(),
        }
    }

    /// Registers an adapter manually.
    pub fn register(&mut self, adapter: Arc<dyn ToolAdapter>) {
        self.adapters.insert(adapter.id(), adapter);
    }

    /// Gets an adapter by its ID.
    pub fn get(&self, id: &str) -> Option<Arc<dyn ToolAdapter>> {
        self.adapters.get(id).cloned()
    }

    /// Lists all registered adapter IDs, sorted alphabetically.
    pub fn list_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.adapters.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Returns a registry populated with all adapters registered via `inventory`.
    ///
    /// Note: For this to work with statically linked crates, the crates must be
    /// referenced somewhere in the binary to prevent the linker from stripping them.
    pub fn from_inventory() -> Self {
        let mut registry = Self::new();
        for registration in inventory::iter::<AdapterRegistration> {
            registry.register((registration.factory)());
        }
        registry
    }

    /// Alias for `from_inventory` to maintain backward compatibility where needed,
    /// but preferred use is `from_inventory()`.
    pub fn default_registry() -> Self {
        Self::from_inventory()
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::from_inventory()
    }
}

/// A dummy adapter for testing and M0 requirements.
pub struct TestAdapter;

inventory::submit! {
    AdapterRegistration {
        factory: || Arc::new(TestAdapter)
    }
}

impl ToolAdapter for TestAdapter {
    fn id(&self) -> String {
        "test".to_string()
    }

    fn plan(&self, ctx: &PlanningContext) -> crate::Result<ActionPlan> {
        let mut plan = ActionPlan::new();

        plan.add_action(crate::plan::Action::WriteFile {
            path: "MACC_GENERATED.txt".to_string(),
            content:
                "This is a test file generated by MACC.\nDeterministic content for verification.\n"
                    .as_bytes()
                    .to_vec(),
            scope: crate::plan::Scope::Project,
        });

        plan.add_action(crate::plan::Action::WriteFile {
            path: ".macc/test-output.json".to_string(),
            content: r#"{ 
  "status": "success",
  "adapter": "test",
  "purpose": "integration-testing",
  "api_key": "YOUR_API_KEY_HERE"
}
"#
            .as_bytes()
            .to_vec(),
            scope: crate::plan::Scope::Project,
        });

        plan.add_action(crate::plan::Action::WriteFile {
            path: ".env.example".to_string(),
            content: "DATABASE_URL=${DATABASE_URL}\nSTRIPE_KEY=REPLACE_ME\n"
                .as_bytes()
                .to_vec(),
            scope: crate::plan::Scope::Project,
        });

        if let Some(content) = crate::mcp_json::render_project_mcp_json(ctx.resolved) {
            plan.add_action(crate::plan::Action::WriteFile {
                path: ".mcp.json".to_string(),
                content: content.into_bytes(),
                scope: crate::plan::Scope::Project,
            });
        }

        Ok(plan)
    }
}

/// A mock adapter that returns a pre-defined plan, useful for UI testing.
pub struct MockAdapter {
    pub id: String,
    pub plan: ActionPlan,
}

impl ToolAdapter for MockAdapter {
    fn id(&self) -> String {
        self.id.clone()
    }

    fn plan(&self, _ctx: &PlanningContext) -> crate::Result<ActionPlan> {
        Ok(self.plan.clone())
    }
}
