use macc_core::{resolve::ResolvedConfig, ToolAdapter};
use serde_json::{Map as JsonMap, Value as JsonValue};
use std::collections::{BTreeMap, BTreeSet};

const DEFAULT_MODEL: &str = "Gemini Neon (Low)";

#[derive(Debug, Clone)]
pub struct AgyConfig {
    pub model: String,
    pub sandbox: bool,
    pub mcp_servers: BTreeMap<String, serde_json::Value>,
    pub tool_config: JsonValue,
}

impl AgyConfig {
    pub fn from_resolved(resolved: &ResolvedConfig) -> Self {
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

        let model = tool_config
            .pointer("/model")
            .and_then(|v| v.as_str())
            .unwrap_or(DEFAULT_MODEL)
            .to_string();

        let sandbox = tool_config
            .pointer("/sandbox")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        Self {
            model: crate::AgyAdapter.canonical_model(model),
            sandbox,
            mcp_servers,
            tool_config,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use macc_core::resolve::{ResolvedConfig, ResolvedSelectionsConfig, ResolvedStandardsConfig};

    #[test]
    fn catalog_and_adapter_agree_on_models_and_tiers() {
        use macc_core::tool::{FieldKindSpec, ToolSpecLoader};
        let (specs, _) = ToolSpecLoader::new(vec![]).load_all_with_embedded();
        let spec = specs.iter().find(|spec| spec.id == "agy").unwrap();
        let field = |id: &str| spec.fields.iter().find(|f| f.id == id).unwrap();
        let model = field("model");
        let FieldKindSpec::Enum { options } = &model.kind else {
            panic!("Missing AGY model list")
        };
        assert_eq!(options.iter().collect::<BTreeSet<_>>().len(), 23);
        assert_eq!(options.len(), 23);
        assert!(options.iter().any(|name| name == DEFAULT_MODEL));
        assert_eq!(model.default.as_ref().unwrap(), DEFAULT_MODEL);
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

    #[test]
    fn test_agy_config_defaults() {
        let resolved = ResolvedConfig {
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
        };

        let config = AgyConfig::from_resolved(&resolved);
        assert_eq!(config.model, DEFAULT_MODEL);
        assert!(config.sandbox);
    }
}
