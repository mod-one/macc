//! One scoped set of references for editing, conflict resolution and verification.
use super::{git, Diagnosis, Intervention};
use macc_core::coordinator::{decisions as dm, model::Task, precondition_scope};
use macc_core::{MaccError, Result};
use serde_json::{json, Value};
use std::path::Path;

pub(in super::super) fn documents_only(task: &Task) -> bool {
    task.category.as_deref() == Some("documentation")
        || task
            .extra
            .get("steps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|s| s.to_ascii_lowercase().contains("documentation only"))
}

fn allowed(task: &Task, path: &str) -> bool {
    if !precondition_scope::writable(task, path) {
        return false;
    }
    if !documents_only(task) {
        return true;
    }
    let steps = task.extra.get("steps").and_then(Value::as_array);
    let mentioned = |name: &str| {
        steps
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .flat_map(str::split_whitespace)
            .any(|word| {
                word.trim_matches(|c: char| {
                    matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ':' | ';' | '.')
                }) == name
            })
    };
    if path.ends_with("/manifest.json")
        && (mentioned(path)
            || (path.ends_with(&format!("/{}/manifest.json", task.id))
                && mentioned(&path.replace(&task.id, "<task-id>"))))
    {
        return true;
    }
    if !matches!(
        path.rsplit('.').next(),
        Some("md" | "mdx" | "rst" | "txt" | "adoc")
    ) {
        return false;
    }
    if let Some(spec) = task.extra.get("spec_targets") {
        return spec["documents"]
            .as_array()
            .is_some_and(|targets| targets.iter().any(|t| t.as_str() == Some(path)));
    }
    true
}

pub(in super::super) fn require_scope(task: &Task, paths: &[String]) -> Result<()> {
    if let Some(path) = paths.iter().find(|p| !allowed(task, p)) {
        return Err(MaccError::Validation(format!(
            "Repair outside {} PRD scope at {path}. Original work retained.",
            task.id
        )));
    }
    Ok(())
}

pub(super) fn targets<'a>(report: &'a Intervention, diagnosis: &Diagnosis) -> Vec<&'a Task> {
    report
        .incident
        .tasks
        .iter()
        .filter(|t| diagnosis.task_ids.contains(&t.id))
        .collect()
}

pub(super) fn validate_source(
    path: &Path,
    report: &Intervention,
    diagnosis: &Diagnosis,
) -> Result<()> {
    let targets = targets(report, diagnosis);
    if targets
        .iter()
        .any(|task| documents_only(task) || task.extra.contains_key("change_scope"))
    {
        let names = super::super::candidate::checked_paths(path)?;
        for task in targets {
            if documents_only(task) {
                validate_integrated(path, task)?;
            } else {
                require_scope(task, &names)?;
            }
        }
    }
    Ok(())
}

// Include project-wide reference precedence, never another root's task body,
// runtime data or pending decision requests.
fn reference_rules(graph: &Value) -> Value {
    let mut rules = json!({});
    for key in [
        "prd_scope",
        "global_constraints",
        "integration_policy",
        "execution_policy",
        "evidence_protocol",
        "product_references",
    ] {
        if let Some(value) = graph.get(key) {
            rules[key] = value.clone();
        }
    }
    rules
}

// Projects without decision storage still have a PRD. Do not copy rules
// from a different queue entry when looking at an older incident.
fn file_rules(root: &Path, ids: &[String]) -> Result<Option<Value>> {
    let config = macc_core::ProjectPaths::from_root(root).config_path;
    if !config.exists() || ids.is_empty() {
        return Ok(None);
    }
    let config = macc_core::load_canonical_config(&config)?;
    let cfg = config.automation.coordinator.as_ref();
    let source = macc_core::prd_queue::active_path(root, cfg, None)?;
    if !source.try_exists().map_err(|e| super::io(&source, e))? {
        return Ok(None);
    }
    let absolute = source.canonicalize().map_err(|e| super::io(&source, e))?;
    if !absolute.starts_with(root.canonicalize().map_err(|e| super::io(root, e))?) {
        return Err(MaccError::Validation("Repair PRD outside project".into()));
    }
    let graph: Value = super::read_json(&absolute)?;
    let Some(tasks) = graph["tasks"].as_array() else {
        return Ok(None);
    };
    Ok(ids
        .iter()
        .all(|id| tasks.iter().any(|t| t["id"] == id.as_str()))
        .then(|| reference_rules(&graph)))
}

pub(in super::super) fn authority(
    root: &Path,
    report: &Intervention,
    diagnosis: &Diagnosis,
) -> Result<String> {
    let policy = dm::policy(root)?;
    let active = policy.enabled.then(|| dm::active_plan(root)).transpose()?;
    let rules = match &active {
        Some((_, plan)) => Some(reference_rules(&plan.graph)),
        None => file_rules(root, &diagnosis.task_ids)?,
    };
    let mut authorities = Vec::new();
    for task in targets(report, diagnosis) {
        let mut contract = json!({"id":task.id,"category":task.category,"title":task.title});
        contract["assignment_digest"] =
            json!(macc_core::coordinator::control::task_revision(task)?);
        for key in [
            "scope_ref",
            "description",
            "objective",
            "result",
            "steps",
            "requirements",
            "alternatives",
            "acceptance_criteria",
            "spec_targets",
            "change_scope",
            "references",
            "product_references",
            "verification",
            "decision_refs",
        ] {
            if let Some(value) = task.extra.get(key) {
                contract[key] = value.clone();
            }
        }
        if let Some((store, plan)) = &active {
            let bindings =
                if macc_core::coordinator::phase_diagnostics::worker_patch_candidate(task)
                    && diagnosis.owner_wait.is_none()
                {
                    let context = store.context(
                        plan,
                        &task.id,
                        "supervisor-handoff",
                        task.current_phase(),
                        &policy,
                    )?;
                    contract["contract_digest"] = json!(context.contract_digest);
                    contract["context_digest"] = json!(context.context_digest);
                    context.bindings
                } else {
                    store.applicable_owner_answers(plan, &task.id)?
                };
            contract["plan"] = json!(plan.id);
            contract["decisions"]=Value::Array(bindings.iter().map(|d|json!({
                "id":d.id,"version":d.version,"status":d.status,"answer":d.resolution.as_ref().map(|r|&r.text),
                "conditions":d.resolution.as_ref().map(|r|&r.conditions)
            })).collect());
        }
        if documents_only(task) {
            contract["restriction"]=json!("Documentation only. Edit only authorized documents and required manifest. Do not edit product code, tests, PRDs or the reference. Use existing checks.");
        }
        authorities.push(contract);
    }
    Ok(
        json!({"incident":report.incident.id,"reference_rules":rules,"tasks":authorities})
            .to_string(),
    )
}

/// Keep a pre-upgrade added test in its slot. Only new, separately added tests
/// can be omitted from an overlapping documentation handoff. Never suppress
/// a change to an existing test, a worker file or another forbidden file.
pub(in super::super) fn exclusions(
    task: &Task,
    slot: &Path,
    paths: &[String],
) -> Result<Vec<String>> {
    if !documents_only(task) {
        require_scope(task, paths)?;
        return Ok(vec![]);
    }
    let added = git(
        slot,
        &[
            "diff",
            "--cached",
            "--no-renames",
            "--diff-filter=A",
            "--name-only",
            "-z",
        ],
    )?;
    let mut excluded = Vec::new();
    for name in paths.iter().filter(|p| !allowed(task, p)) {
        if added.split_terminator('\0').any(|p| p == name)
            && name
                .split('/')
                .any(|s| matches!(s, "test" | "tests" | "__tests__"))
        {
            excluded.push(name.clone());
        } else {
            require_scope(task, std::slice::from_ref(name))?;
        }
    }
    Ok(excluded)
}

/// Native integrity checks always apply, including on projects without an
/// explicit command suite. They cannot substitute for independent acceptance.
pub(super) fn validate_integrated(path: &Path, task: &Task) -> Result<()> {
    let names = super::super::candidate::checked_paths(path)?;
    require_scope(task, &names)?;
    if documents_only(task) {
        for name in &names {
            let entry = git(
                path,
                &["--literal-pathspecs", "ls-files", "-s", "-z", "--", name],
            )?;
            if !entry.starts_with("100644 ") {
                return Err(MaccError::Validation(format!(
                    "Documentation target must remain a regular non-executable file: {name}"
                )));
            }
        }
    }
    let check = macc_core::git::run_git_output_mapped(
        path,
        &["diff", "--cached", "--check", "--no-ext-diff"],
        "check integrated patch",
    )?;
    if !check.status.success() {
        // Git emits path:line findings on stdout. Avoid echoing source lines.
        let locations = String::from_utf8_lossy(&check.stdout)
            .lines()
            .filter(|line| !line.starts_with('+'))
            .take(10)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(MaccError::Validation(format!(
            "Integrated git diff --cached --check failed: {locations} {}",
            String::from_utf8_lossy(&check.stderr)
        )));
    }
    let present = git(
        path,
        &[
            "diff",
            "--cached",
            "--no-renames",
            "--diff-filter=AMT",
            "--name-only",
            "-z",
        ],
    )?;
    for name in present
        .split_terminator('\0')
        .filter(|p| p.ends_with(".json") && documents_only(task))
    {
        let raw = git(path, &["cat-file", "blob", &format!(":{name}")])?;
        serde_json::from_str::<Value>(&raw).map_err(|e| {
            MaccError::Validation(format!("Invalid integrated JSON at {name}: {e}"))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plan_reference_precedence_is_included_without_unrelated_tasks() {
        let rules = reference_rules(&json!({
            "product_references":{"route":"events"},
            "execution_policy":{"authority":"Mobile mockup"},
            "tasks":[{"id":"other"}],
            "decision_requests":["not resolved"]
        }));
        assert_eq!(rules["execution_policy"]["authority"], "Mobile mockup");
        assert_eq!(rules["product_references"]["route"], "events");
        assert_eq!(rules.as_object().unwrap().len(), 2);
    }
    fn documentation() -> Task {
        serde_json::from_value(json!({
            "id":"SPEC","category":"documentation",
            "steps":["Document the mockup and publish evidence/SPEC/manifest.json"],
            "spec_targets":{"documents":["docs/mobile.md","docs/protected.md"]},
            "change_scope":{"read_only_paths":["docs/protected.md"]}
        }))
        .unwrap()
    }

    #[test]
    fn documents_and_named_manifest_do_not_grant_test_code_or_reference_access() {
        let task = documentation();
        for p in ["docs/mobile.md", "evidence/SPEC/manifest.json"] {
            assert!(allowed(&task, p));
        }
        for p in [
            "docs/protected.md",
            "docs/unrelated.md",
            "evidence/B/manifest.json",
            "SPEC/manifest.json",
            "tests/check.py",
            "src/product.ts",
            "docs/reference.html",
        ] {
            assert!(!allowed(&task, p), "{p}");
        }
    }

    #[test]
    fn native_checks_reject_invalid_staged_manifest_even_if_the_working_copy_is_valid() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]).unwrap();
        let file = root.join("evidence/SPEC/manifest.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{\n").unwrap();
        git(root, &["add", "."]).unwrap();
        std::fs::write(&file, "{}\n").unwrap();
        assert!(validate_integrated(root, &documentation())
            .unwrap_err()
            .to_string()
            .contains("Invalid integrated JSON"));
        git(root, &["add", "."]).unwrap();
        validate_integrated(root, &documentation()).unwrap();
        std::fs::write(&file, "{}  \n").unwrap();
        git(root, &["add", "."]).unwrap();
        assert!(validate_integrated(root, &documentation())
            .unwrap_err()
            .to_string()
            .contains("evidence/SPEC/manifest.json:1"));
    }
}
