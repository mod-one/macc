use macc_core::{
    resolve::ResolvedConfig,
    tool::{ToolSpec, ToolSpecLoader},
    MaccError, ToolAdapter,
};
use serde_json::{Map as JsonMap, Value as JsonValue};
use std::collections::{BTreeMap, BTreeSet};

fn embedded_spec() -> Option<&'static ToolSpec> {
    static SPEC: std::sync::LazyLock<Option<ToolSpec>> = std::sync::LazyLock::new(|| {
        let (specs, _) = ToolSpecLoader::new(vec![]).load_all_with_embedded();
        specs.into_iter().find(|spec| spec.id == "agy")
    });
    SPEC.as_ref()
}

#[derive(Debug, Clone)]
pub struct AgyConfig {
    pub model: String,
    pub sandbox: bool,
    pub mcp_servers: BTreeMap<String, serde_json::Value>,
    pub tool_config: JsonValue,
}

impl AgyConfig {
    pub fn from_resolved(resolved: &ResolvedConfig) -> macc_core::Result<Self> {
        let tool_config = resolved
            .tools
            .config
            .get("agy")
            .or_else(|| resolved.tools.specific.get("agy"))
            .cloned()
            .unwrap_or_else(|| JsonValue::Object(JsonMap::new()));

        let mut mcp_servers = BTreeMap::new();
        let selection_ids: BTreeSet<String> = resolved.selections.mcp.iter().cloned().collect();
        for template in &resolved.mcp_templates {
            if selection_ids.contains(&template.id) {
                mcp_servers.insert(
                    template.id.clone(),
                    macc_core::mcp_json::template_to_value(template),
                );
            }
        }

        let model = match tool_config.get("model").and_then(JsonValue::as_str) {
            Some(model) => model.to_owned(),
            None => embedded_spec()
                .and_then(|spec| spec.model_tiers.get("standard"))
                .ok_or_else(|| {
                    MaccError::Validation("Missing standard model in embedded AGY catalog".into())
                })?
                .model
                .clone(),
        };

        let sandbox = tool_config
            .pointer("/sandbox")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        Ok(Self {
            model: crate::AgyAdapter.canonical_model(model),
            sandbox,
            mcp_servers,
            tool_config,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use macc_core::resolve::{ResolvedConfig, ResolvedSelectionsConfig, ResolvedStandardsConfig};

    #[test]
    fn catalog_and_adapter_agree_on_models_and_tiers() {
        use macc_core::tool::FieldKindSpec;
        let spec = embedded_spec().unwrap();
        let field = |id: &str| spec.fields.iter().find(|f| f.id == id).unwrap();
        let model = field("model");
        let FieldKindSpec::Enum { options } = &model.kind else {
            panic!("Missing AGY model list")
        };
        assert_eq!(options.iter().collect::<BTreeSet<_>>().len(), 23);
        assert_eq!(options.len(), 23);
        assert_eq!(
            model.default.as_ref().unwrap(),
            spec.model_tiers["standard"].model.as_str()
        );
        for tier in ["mini", "standard", "heavy"] {
            let selector = field(&format!("tier_{tier}_model"));
            assert_eq!(selector.kind, model.kind);
            let name = &spec.model_tiers[tier].model;
            assert!(options.contains(name));
            assert_eq!(selector.default.as_ref().unwrap(), name.as_str());
        }
        for name in options {
            if name.starts_with("Gemini Neon ") || name.starts_with("Gemini Hydrogen ") {
                let previous = name.replacen("Gemini ", "Gemini 4 ", 1);
                assert_eq!(crate::AgyAdapter.canonical_model(previous), *name);
            }
        }
        for name in ["gemini-4-neon-low", "Gemini 4 Neon (Custom)", "custom"] {
            assert_eq!(crate::AgyAdapter.canonical_model(name.into()), name);
        }
    }

    fn resolved_config() -> ResolvedConfig {
        ResolvedConfig {
            version: "v1".to_string(),
            tools: macc_core::resolve::ResolvedToolsConfig {
                enabled: vec!["agy".to_string()],
                ..Default::default()
            },
            standards: ResolvedStandardsConfig {
                path: None,
                inline: BTreeMap::new(),
            },
            selections: ResolvedSelectionsConfig {
                skills: Vec::new(),
                agents: Vec::new(),
                mcp: Vec::new(),
            },
            mcp_templates: Vec::new(),
            automation: macc_core::config::AutomationConfig::default(),
            settings: macc_core::config::SettingsConfig::default(),
            context: None,
            skills_run_policy: None,
        }
    }

    #[test]
    fn unset_model_uses_the_catalog_default_in_workspace_settings() {
        let config = AgyConfig::from_resolved(&resolved_config()).unwrap();
        let settings: JsonValue =
            serde_json::from_str(&crate::emit::settings_json::render_settings_json(&config))
                .unwrap();
        let model = embedded_spec()
            .unwrap()
            .fields
            .iter()
            .find(|field| field.id == "model")
            .unwrap();
        assert_eq!(settings["model"], *model.default.as_ref().unwrap());
        assert_eq!(settings["sandbox"], true);
    }

    #[test]
    fn explicit_model_takes_precedence_over_the_catalog() {
        let mut resolved = resolved_config();
        for (requested, expected) in [
            ("Gemini Neon (Low)", "Gemini Neon (Low)"),
            ("Gemini 4 Neon (High)", "Gemini Neon (High)"),
            ("custom", "custom"),
        ] {
            resolved
                .tools
                .config
                .insert("agy".into(), serde_json::json!({"model": requested}));
            assert_eq!(AgyConfig::from_resolved(&resolved).unwrap().model, expected);
        }
    }
}
