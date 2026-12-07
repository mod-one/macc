//! `macc coordinator recovery-refs`: inspect and prune retained-work backups.
use macc_core::coordinator::recovery_refs as refs;
use macc_core::{MaccError, ProjectPaths, Result};

const USAGE: &str = "macc coordinator recovery-refs [list|prune [--keep N] [--dry-run]]\nBackups of retained task work live under refs/macc/recovery/. prune removes backups whose content duplicates a newer backup of the same task, and distinct backups older than the newest N per task (default 3). Backups named by the task registry (for example in a conflict message) and refs not attributed to a task are never removed.";

pub(crate) fn is_mutation(args: &[String]) -> bool {
    args.first().is_some_and(|a| a == "prune") && !args.iter().any(|a| a == "--dry-run")
}

pub fn handle(paths: &ProjectPaths, args: &[String]) -> Result<()> {
    let action = args.first().map(String::as_str).unwrap_or("list");
    let mut keep = refs::DEFAULT_KEEP_PER_TASK;
    let mut dry_run = action == "list";
    let mut rest = args.iter().skip(1);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--keep" => {
                keep = rest
                    .next()
                    .and_then(|v| v.parse().ok())
                    .filter(|v: &usize| *v >= 1)
                    .ok_or_else(|| MaccError::Validation("--keep requires a number >= 1".into()))?;
            }
            other => {
                return Err(MaccError::Validation(format!(
                    "Unknown argument: {other}\n{USAGE}"
                )))
            }
        }
    }
    match action {
        "help" | "--help" => {
            println!("{USAGE}");
            return Ok(());
        }
        "list" | "prune" => {}
        other => {
            return Err(MaccError::Validation(format!(
                "Unknown action: {other}\n{USAGE}"
            )))
        }
    }
    let protected = refs::registry_references(&paths.root);
    let plan = refs::plan(&paths.root, keep, &protected, None)?;
    for (label, list) in [("duplicate", &plan.duplicates), ("expired", &plan.expired)] {
        for backup in list {
            println!("{label:9} {} {}", backup.task_id, backup.content_ref);
        }
    }
    for name in &plan.protected {
        println!("protected {name}");
    }
    for name in &plan.unattributed {
        println!("untouched {name}");
    }
    if dry_run {
        println!(
            "Plan (keep {keep} per task, nothing removed): {}",
            plan.summary()
        );
        return Ok(());
    }
    let removed = refs::apply(&paths.root, &plan)?;
    println!("Removed {removed} backup(s): {}", plan.summary());
    Ok(())
}
