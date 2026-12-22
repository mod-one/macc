//! Retry only a provider's rejected selection, never an invalid or applied proposal.
use super::{dm, Agent, ProjectPaths};
use macc_core::{
    coordinator::error_normalizer::{CanonicalClass, NormalizerRegistry, ToolError},
    supervisor::live::response_activity::ResponseActivity,
};

pub(super) fn corrected(paths: &ProjectPaths, job: &dm::SupervisedResponse, agent: &Agent) -> bool {
    if job.status != "failed" || job.acknowledged_at.is_some() || job.proposal.is_some() {
        return false;
    }
    let Ok(Some(activity)) = ResponseActivity::read(&paths.root, job) else {
        return false;
    };
    if activity.tool != agent.id || activity.model == agent.model || agent.model.trim().is_empty() {
        return false;
    }
    let parent = paths
        .root
        .join(".macc/log/supervisor/responses")
        .join(super::super::report::slug(&job.id));
    if activity.log_dir.parent() != Some(parent.as_path()) {
        return false;
    }
    let read = |file: &str| {
        let path = activity.log_dir.join(file);
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_file() || meta.len() > 65536 {
            return None;
        }
        std::fs::read(path).ok()
    };
    let Some(result) =
        read("result.json").and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
    else {
        return false;
    };
    if result["job_id"] != job.id
        || result["owner"] != activity.owner
        || result["status"] != "failed"
        || result["detail"] != job.detail
    {
        return false;
    }
    let Some(error) =
        read("tool-error.json").and_then(|b| serde_json::from_slice::<ToolError>(&b).ok())
    else {
        return false;
    };
    if error.provider != agent.id {
        return false;
    }
    match error.canonical_class {
        CanonicalClass::ModelUnavailable => true,
        // Older runs classified model selection failures as E901.
        CanonicalClass::Unknown => NormalizerRegistry::from_inventory()
            .get(&agent.id)
            .and_then(|n| n.normalize(1, &error.raw_message, ""))
            .is_some_and(|e| e.canonical_class == CanonicalClass::ModelUnavailable),
        _ => false,
    }
}
