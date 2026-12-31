mod resume;
use macc_core::service::coordinator_workflow::{CoordinatorStatus, PsProcessEntry};
pub(crate) use resume::format_summary as resume_summary;
use std::path::Path;

pub(crate) fn print_processes(processes: &[PsProcessEntry]) {
    let width = |field: fn(&PsProcessEntry) -> &str| {
        processes
            .iter()
            .map(|p| field(p).chars().count())
            .max()
            .unwrap_or(0)
            .max(12)
    };
    let task = width(|p| &p.task_id);
    let claim = width(|p| p.claim_id.as_deref().unwrap_or("-"));
    let session = width(|p| p.session_id.as_deref().unwrap_or("-"));
    let tool = width(|p| &p.tool);
    let header = format!(
        "{:<task$} {:<claim$} {:<session$} {:<tool$} {:>8} {:>8} {:<10} {:<12} WORKTREE",
        "TASK ID", "CLAIM ID", "SESSION ID", "TOOL", "PID", "PGID", "STATUS", "HEARTBEAT"
    );
    println!("{header}");
    println!("{}", "-".repeat(header.len()));
    let number = |id: Option<i64>| id.map_or_else(|| "-".into(), |n| n.to_string());
    for p in processes {
        println!(
            "{:<task$} {:<claim$} {:<session$} {:<tool$} {:>8} {:>8} {:<10} {:<12} {}",
            p.task_id,
            p.claim_id.as_deref().unwrap_or("-"),
            p.session_id.as_deref().unwrap_or("-"),
            p.tool,
            number(p.pid),
            number(p.pgid),
            p.status,
            p.heartbeat,
            p.worktree
        );
    }
}

pub(crate) fn print_status_summary(registry_path: &Path, status: &CoordinatorStatus) {
    println!("Registry: {}", registry_path.display());
    println!("Tasks: {}", status.total);
    println!("  todo: {}", status.todo);
    println!("  active: {}", status.active);
    println!("  blocked: {}", status.blocked);
    println!("  merged: {}", status.merged);
    if status.paused {
        println!("Paused: yes");
        if let Some(task) = &status.pause_task_id {
            println!("  task: {}", task);
        }
        if let Some(phase) = &status.pause_phase {
            println!("  phase: {}", phase);
        }
        if let Some(reason) = &status.pause_reason {
            println!("  reason: {}", reason);
        }
    } else {
        println!("Paused: no");
    }
    let resume = status
        .last_run_summary
        .as_ref()
        .filter(|_| !status.running)
        .and_then(resume_summary);
    if let Some(text) = &resume {
        print!("{text}");
    } else {
        if let Some(latest_error) = &status.latest_error {
            println!("Latest error: {}", latest_error);
        }
        if let Some(summary) = &status.last_run_summary {
            if let Some(note) = &summary.supervisor {
                println!("Last result: {}", summary.headline);
                println!("  Cause: {}", summary.cause);
                print_supervisor_note(note);
            } else {
                print_previous_diagnosis(summary);
            }
        }
    }
    if let Some(report) = &status.failure_report {
        println!("Failure report:");
        println!("  kind: {:?}", report.kind);
        println!("  source: {}", report.source);
        println!("  blocking: {}", report.blocking);
        if let Some(task) = &report.task_id {
            println!("  task: {}", task);
        }
        if let Some(phase) = &report.phase {
            println!("  phase: {}", phase);
        }
        if let Some(event_type) = &report.event_type {
            println!("  event: {}", event_type);
        }
        if resume.is_none() && !report.suggested_fixes.is_empty() {
            println!("  suggested fixes:");
            for fix in &report.suggested_fixes {
                println!("    - {}", fix);
            }
        }
    }
}

pub(crate) fn print_supervisor_note(note: &macc_core::service::run_summary::SupervisorAnnotation) {
    println!("  {}: {}", note.heading(), note.diagnosis);
    if let Some(result) = &note.outcome {
        println!("  Outcome: {result}");
    }
    if let Some(action) = &note.next_action {
        println!("  Supervisor next: {action}");
    }
}

pub(crate) fn print_previous_diagnosis(
    summary: &macc_core::service::run_summary::CoordinatorRunSummary,
) {
    if let Some((run, note)) = summary.previous_diagnosis() {
        println!("Previous incident ({run}):");
        print_supervisor_note(note);
    }
}
