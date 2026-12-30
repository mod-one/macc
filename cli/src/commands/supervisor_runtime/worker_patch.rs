//! A repair that touches retained delivery goes back to its sole owner.
//! Neither that delivery nor its evidence may become a supervisor commit.
use super::{
    candidate, repair::Diagnosis, repair_changes, repair_evidence, report::Intervention, scope,
    tool::Agent,
};
use macc_core::{coordinator::repair_handoff::Overlay, MaccError, Result};
use std::path::Path;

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
            || task.state != "blocked"
            || task.current_phase() != "dev"
            || task.task_runtime.last_error_code.as_deref() != Some("E902")
            || task.task_runtime.completion_kind.as_deref() != Some("error_with_changes")
        {
            return Err(repair_changes::refusal(id, path));
        }
        candidate::checked_paths(slot)?;
        let patch = Overlay::preview(task, slot, resolver).await?;
        let checkout = tempfile::tempdir().map_err(|e| super::io(root, e))?;
        let dest = checkout.path();
        patch.checkout(root, dest)?;
        prepare_checkout(root, dest, Some(agent))?;
        let preview = Self { checkout, patch };
        preview.check()?;
        Ok(Some(preview))
    }

    pub fn check(&self) -> Result<()> {
        let state = repair_evidence::snapshot(self.path())?;
        if state["index_tree"] != self.patch.tree() || state["content_tree"] != self.patch.tree() {
            return Err(MaccError::Validation(
                "Integrated worker candidate changed during validation; handoff refused".into(),
            ));
        }
        repair_evidence::require_changes(self.path())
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
            && t.state == "blocked"
            && t.current_phase() == "dev"
            && t.task_runtime.last_error_code.as_deref() == Some("E902")
            && t.task_runtime.completion_kind.as_deref() == Some("error_with_changes")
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
