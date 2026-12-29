//! The coordinator and the runner must agree before spending a provider attempt.
use super::*;

pub(super) fn changed_fields(before: &Checkpoint, after: &Checkpoint) -> Vec<String> {
    let a = before.decision_context.as_ref().unwrap_or(&Value::Null);
    let b = after.decision_context.as_ref().unwrap_or(&Value::Null);
    let mut fields = Vec::new();
    for key in ["plan_id", "contract_digest"] {
        if a[key] != b[key] {
            fields.push(key.to_owned());
        }
    }
    if a["context_digest"] != b["context_digest"] {
        let start = fields.len();
        if let (Some(old), Some(new)) = (a["fields"].as_object(), b["fields"].as_object()) {
            for key in old
                .keys()
                .chain(new.keys())
                .collect::<std::collections::BTreeSet<_>>()
            {
                if old.get(key) != new.get(key) {
                    fields.push(key.clone());
                }
            }
        }
        if fields.len() == start {
            fields.push("context_digest".into());
        }
    }
    fields.extend(
        recovery::changed_fields(&before.mandatory_task, &after.mandatory_task)
            .into_iter()
            .map(|name| format!("task.{name}")),
    );
    if before.branch != after.branch {
        fields.push("branch".into());
    }
    if before.worktree != after.worktree {
        fields.push("worktree".into());
    }
    if before.source_revision != after.source_revision {
        fields.push("source_revision".into());
    }
    if before.worktree_dirty_digest != after.worktree_dirty_digest {
        fields.push("worktree_dirty_digest".into());
    }
    for path in before
        .source_hashes
        .keys()
        .chain(after.source_hashes.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        if before.source_hashes.get(path) != after.source_hashes.get(path) {
            fields.push(format!("source_hashes.{path}"));
        }
    }
    fields
}

pub(super) fn refusal_fields(previous: &Checkpoint, current: &Checkpoint) -> Vec<String> {
    let mut fields = changed_fields(previous, current);
    if fields.is_empty() {
        fields.push("validation_state".into());
    }
    fields
}

pub(super) fn validate(
    root: &Path,
    db: &rusqlite::Connection,
    previous: &Checkpoint,
    c: &Checkpoint,
    prior_validation: &str,
) -> Result<(bool, Vec<&'static str>)> {
    let fresh_review =
        prior_validation == "fresh_review_required" && recovery::fresh_review(root, previous, c)?;
    let mut reasons = Vec::new();
    if prior_validation == "fresh_review_required" && !fresh_review {
        reasons.push("fresh review requires the assigned worker and a verified current contract");
    }
    if prior_validation == "needs_reconciliation" {
        reasons.push("a prior checkpoint still requires reviewed reconciliation");
    }
    if previous.project_id != c.project_id || previous.task_id != c.task_id {
        reasons.push("project or task changed");
    }
    if previous.worktree != c.worktree
        && !super::slot_reassignment::allowed(root, &previous.worktree, &c.worktree, &c.task_id)
    {
        reasons.push("execution worktree changed");
    }
    if previous.worktree != c.worktree {
        lifecycle::idle(db, &previous.worktree)?;
    }
    if !crate::coordinator::decisions::compatible_checkpoint_binding(
        &previous.decision_context,
        &c.decision_context,
    ) && !fresh_review
    {
        reasons.push("binding decisions or task context changed; reconcile before resuming");
    }
    if previous.source_hashes != c.source_hashes && !fresh_review {
        reasons.push("mandatory PRD or specification sources changed");
    }
    // A verified, not-yet-consumed handoff is an exact checkout. A
    // descendant alone is insufficient until a new invocation starts.
    if previous.reason == recovery::handoff::VERIFIED {
        if previous.source_revision != c.source_revision
            || previous.worktree != c.worktree
            || previous.branch != c.branch
            || previous.worktree_dirty_digest != c.worktree_dirty_digest
            || previous.worktree_content_digest != c.worktree_content_digest
        {
            reasons.push("the verified Git handoff changed before dispatch");
        }
    } else if !git_state::descends_from(Path::new(&c.worktree), &previous.source_revision) {
        reasons.push("current Git HEAD does not descend from the checkpoint revision");
    }

    Ok((fresh_review, reasons))
}

/// Read-only gate. The runner repeats this under its transaction and owns
/// checkpoint creation. No invocation, review slot or lease is spent here.
pub(crate) fn verify_launch(root: &Path, task: &str, phase: &str, worker: &Path) -> Result<()> {
    if !matches!(phase, "dev" | "fix" | "test" | "testing" | "review")
        || !root.join(".macc/memory.db").exists()
        || !super::is_sqlite(root)?
    {
        return Ok(());
    }
    let _guard = super::authority_lock::checkpoint_lock(root, "checkpoint-launch")?;
    reservation::check(root, task, worker)?;
    let (db, a) = db::active(root)?;
    if !ready(&db)? {
        return Ok(());
    }
    let role = crate::coordinator::session_identity::role_for_phase(phase);
    let Some(previous) = latest(&db, &a.project_id, task, role)? else {
        return Ok(());
    };
    let prior: String = sql(db.query_row(
        "SELECT validation_state FROM task_checkpoints WHERE id=?1",
        [&previous.id],
        |r| r.get(0),
    ))?;
    let mut current = previous.clone();
    current.phase = phase.into();
    current.worktree = worker.display().to_string();
    current.branch = git_state::text(worker, &["symbolic-ref", "--short", "HEAD"])?;
    current.source_revision = crate::git::head_commit(worker)?;
    (current.mandatory_task, current.source_hashes) = git_state::task_sources(worker, task)?;
    current.decision_context = crate::coordinator::decisions::checkpoint_binding(root, task)?;
    let (_, reasons) = validate(root, &db, &previous, &current, &prior)?;
    if !reasons.is_empty() {
        return Err(error(format!(
            "{}: task {task} phase={phase} checkpoint {}. Changed fields: {}. {}",
            recovery::CODE,
            previous.id,
            refusal_fields(&previous, &current).join(", "),
            reasons.join("; ")
        )));
    }
    Ok(())
}
