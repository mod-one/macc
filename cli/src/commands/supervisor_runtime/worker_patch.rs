//! A repair that touches retained delivery goes back to its sole owner.
//! Neither that delivery nor its evidence may become a supervisor commit.
use super::{
    candidate, repair::Diagnosis, repair_changes, repair_evidence, report::Intervention, scope,
    tool::Agent,
};
use macc_core::coordinator::{model::Task, phase_diagnostics::worker_patch_candidate};
use macc_core::{coordinator::repair_handoff::Overlay, MaccError, Result};
use std::path::Path;

pub(super) fn correction(task: &Task) -> bool {
    task.current_phase() == "fix" && worker_patch_candidate(task) && !scope::waiting(task)
}

pub(super) fn prepare_checkout(root: &Path, dest: &Path, agent: Option<&Agent>) -> Result<()> {
    let local = dest.join(".macc");
    if local.is_symlink() {
        return Err(MaccError::Validation(
            "Unsafe .macc symlink in worker candidate".into(),
        ));
    }
    std::fs::create_dir_all(&local).map_err(|e| super::io(&local, e))?;
    let exclude = dest.join(".git/info/exclude");
    let rules = super::repair::git(
        root,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ],
    )?;
    let mut contents = match std::fs::read(&rules) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => return Err(super::io(Path::new(&rules), e)),
    };
    contents.extend_from_slice(b"\n/.macc/\n");
    std::fs::write(&exclude, contents).map_err(|e| super::io(&exclude, e))?;
    if let Some(agent) = agent {
        agent.prepare_settings(dest)?;
    }
    Ok(())
}

pub(super) struct Preview {
    checkout: tempfile::TempDir,
    pub patch: Overlay,
}

impl Preview {
    pub fn path(&self) -> &Path {
        self.checkout.path()
    }

    pub async fn isolate(root: &Path, task: &Task, target: &str, agent: &Agent) -> Result<Self> {
        let checkout = tempfile::tempdir().map_err(|e| super::io(root, e))?;
        let patch = Overlay::isolate(root, task, target, checkout.path()).await?;
        prepare_checkout(root, checkout.path(), Some(agent))?;
        let input = Self { checkout, patch };
        input.check_tree()?;
        Ok(input)
    }

    pub fn capture(&mut self, root: &Path, task: &Task, report: &Intervention) -> Result<()> {
        let paths = candidate::checked_paths(self.path())?;
        if let Some(path) = paths
            .iter()
            .find(|p| !macc_core::coordinator::precondition_scope::writable(task, p))
        {
            return Err(MaccError::Validation(format!(
                "Correction outside {} change scope at {path}. Worker preserved.",
                task.id
            )));
        }
        for (id, path) in repair_changes::overlaps(self.path(), &report.incident)? {
            if id != task.id {
                return Err(repair_changes::refusal(&id, &path));
            }
        }
        self.patch.capture_correction(root, self.checkout.path())?;
        self.check()
    }

    pub async fn prepare(
        root: &Path,
        slot: &Path,
        report: &Intervention,
        diagnosis: &Diagnosis,
        agent: &Agent,
        resolver: Option<&dyn macc_core::coordinator::repair_handoff::ConflictResolver>,
    ) -> Result<Option<Self>> {
        let owners = repair_changes::overlaps(slot, &report.incident)?;
        let Some((id, path)) = owners.first() else {
            return Ok(None);
        };
        let task = report
            .incident
            .tasks
            .iter()
            .find(|t| t.id == *id)
            .expect("incident owner");
        if owners.len() != 1
            || diagnosis.task_ids.as_slice() != [id.as_str()]
            || scope::waiting(task)
            || !worker_patch_candidate(task)
            || task.current_phase() != "dev"
        {
            return Err(repair_changes::refusal(id, path));
        }
        let paths = candidate::checked_paths(slot)?;
        let excluded = super::repair::contract::exclusions(task, slot, &paths)?;
        if !excluded.is_empty() {
            if let Some(dir) = &report.log_dir {
                super::report::write_json(
                    &dir.join("excluded-repair-files.json"),
                    &serde_json::json!({"retained_in":slot,"excluded":excluded}),
                )?;
            }
            tracing::warn!(
                ?excluded,
                "Excluded out-of-scope test additions from documentation handoff"
            );
        }
        let patch = Overlay::preview_excluding(task, slot, resolver, &excluded).await?;
        let checkout = tempfile::tempdir().map_err(|e| super::io(root, e))?;
        let dest = checkout.path();
        patch.checkout(root, dest)?;
        prepare_checkout(root, dest, Some(agent))?;
        let preview = Self { checkout, patch };
        preview.check()?;
        Ok(Some(preview))
    }

    pub fn check(&self) -> Result<()> {
        self.check_tree()?;
        repair_evidence::require_changes(self.path())
    }

    pub fn check_tree(&self) -> Result<()> {
        let state = repair_evidence::snapshot(self.path())?;
        if state["index_tree"] != self.patch.tree() || state["content_tree"] != self.patch.tree() {
            return Err(MaccError::Validation(
                "Integrated worker candidate changed during validation; handoff refused".into(),
            ));
        }
        Ok(())
    }
}

/// Only one unfinished delivery may own an intervention's entire patch. Leave
/// sibling roots blocked and visible for their own recovery after this dispatch.
pub(super) fn select_owner(
    diagnosis: &mut Diagnosis,
    incident: &macc_core::supervisor::incident::Incident,
) {
    if diagnosis.task_ids.len() < 2 {
        return;
    }
    let Some(task) = incident.tasks.iter().find(|t| {
        diagnosis.task_ids.contains(&t.id)
            && t.has_worktree_attached()
            && !scope::waiting(t)
            && worker_patch_candidate(t)
    }) else {
        return;
    };
    for id in std::mem::replace(&mut diagnosis.task_ids, vec![task.id.clone()]) {
        if id != task.id && !diagnosis.related_task_ids.contains(&id) {
            diagnosis.related_task_ids.push(id);
        }
    }
}

#[test]
fn separate_workers_cannot_share_a_delivery_patch() {
    let incident = serde_json::from_value(serde_json::json!({
        "id":"i","run_id":"r","epoch":1,"reason":"blocked","recent_events":[],
        "tasks":[{"id":"A","state":"blocked","worktree":{"worktree_path":"worker-01"},
            "task_runtime":{"last_error_code":"E902","completion_kind":"error_with_changes"}},
            {"id":"B","state":"blocked"}]
    }))
    .unwrap();
    let mut diagnosis = Diagnosis {
        task_ids: vec!["A".into(), "B".into()],
        ..Default::default()
    };
    select_owner(&mut diagnosis, &incident);
    assert_eq!(diagnosis.task_ids, ["A"]);
    assert_eq!(diagnosis.related_task_ids, ["B"]);
}

#[test]
fn retained_corrections_exclude_governed_or_out_of_scope_failures() {
    let mut task: Task = serde_json::from_value(serde_json::json!({
        "id":"A","state":"blocked","worktree":{"worktree_path":"worker-01"},
        "task_runtime":{"current_phase":"fix","last_error_code":"E902","completion_kind":"error_with_changes"}
    })).unwrap();
    assert!(correction(&task));
    task.task_runtime.last_error_code = Some("E903".into());
    task.task_runtime.last_error_origin = Some("precondition".into());
    task.task_runtime.completion_kind = Some("precondition_unmet".into());
    task.task_runtime.unmet_preconditions = vec!["DM_PENDING: approval required".into()];
    assert!(!correction(&task));
    task.task_runtime.unmet_preconditions = vec!["Missing replay behavior".into()];
    assert!(correction(&task));
    task.task_runtime.extra.insert(
        "out_of_scope_fix".into(),
        serde_json::json!({"paths":["other.txt"]}),
    );
    assert!(!correction(&task));
}
