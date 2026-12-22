//! Candidate identity for native Android replay. A Git HEAD alone cannot
//! distinguish two workers with different uncommitted changes.
use crate::{git, MaccError, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

pub fn android_session(task: &Value) -> bool {
    let device = &task["device_phase"];
    if device["mode"] != "session" {
        return false;
    }
    if let Some(platform) = device["platform"].as_str() {
        return platform.eq_ignore_ascii_case("android");
    }
    // Existing session PRDs predate device_phase.platform.
    ["scope_ref", "steps", "title", "description"]
        .iter()
        .any(|key| {
            task[key]
                .to_string()
                .to_ascii_lowercase()
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|s| matches!(s, "android" | "apk" | "adb"))
        })
}

pub fn apk_digest(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path).map_err(crate::persistent::error)?;
    let mut hash = Sha256::new();
    if std::io::copy(&mut file, &mut hash).map_err(crate::persistent::error)? == 0 {
        return Err(MaccError::Validation("Empty APK".into()));
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub fn source(root: &Path, task: &Value) -> Result<String> {
    let tree = git::worktree_content_tree(root)?;
    let output = git::run_git_output_mapped(
        root,
        &["ls-tree", "-rz", &tree],
        "bind Android build inputs",
    )?;
    if !output.status.success() {
        return Err(MaccError::Validation(
            "Cannot enumerate Android build candidate".into(),
        ));
    }
    let mut hash = Sha256::new();
    hash.update(git::head_commit(root)?);
    hash.update(task.to_string());
    // Replay writes screenshots and manifests into the PRD's declared evidence
    // directory. Do not mask application resources, scripts or build inputs.
    let evidence = task["result"]
        .as_str()
        .and_then(|v| v.split_whitespace().next())
        .filter(|s| s.starts_with("docs/") && s.ends_with(".json"))
        .and_then(|s| Path::new(s).parent())
        .filter(|p| p.components().count() > 2);
    for entry in output.stdout.split(|b| *b == 0).filter(|v| !v.is_empty()) {
        let name = entry
            .splitn(2, |b| *b == b'\t')
            .nth(1)
            .and_then(|p| std::str::from_utf8(p).ok())
            .map(Path::new);
        if name.is_some_and(|p| {
            evidence.is_some_and(|dir| p.starts_with(dir))
                && matches!(
                    p.extension().and_then(|s| s.to_str()),
                    Some("json" | "png" | "webp" | "jpg" | "mp4" | "xml")
                )
        }) {
            continue;
        }
        hash.update(entry);
        hash.update([0]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

#[test]
fn explicit_platform_precedes_legacy_session_hints() {
    use serde_json::json;
    assert!(android_session(
        &json!({"device_phase":{"mode":"session"},"steps":["deploy android-client"]})
    ));
    for phase in [
        json!({"mode":"deferred"}),
        json!({"mode":"session","platform":"ios"}),
    ] {
        assert!(!android_session(
            &json!({"device_phase":phase,"title":"Android comparison"})
        ));
    }
}

#[test]
fn session_keeps_verbatim_alternatives_from_covered_tasks_only() {
    let tmp = tempfile::tempdir().unwrap();
    let prd = tmp.path().join("prd.json");
    std::fs::write(&prd,serde_json::json!({"tasks":[
        {"id":"VERIFY","device_phase":{"mode":"session","covers":["SERVICE"]},"steps":["Deploy APK"]},
        {"id":"SERVICE","acceptance_criteria":["When unavailable use the simulated provider."]},
        {"id":"OTHER","steps":["No fallback."]}
    ]}).to_string()).unwrap();
    let scoped = super::helpers::scoped_prd_for_task(&prd, "VERIFY").unwrap();
    assert_eq!(scoped["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(scoped["android_validation"], true);
    assert_eq!(
        scoped["validation_contracts"]["SERVICE"]["acceptance_criteria"][0],
        "When unavailable use the simulated provider."
    );
    assert!(scoped["validation_contracts"].get("OTHER").is_none());
}
