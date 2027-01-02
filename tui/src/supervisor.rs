//! Read-only supervisor status strip for the coordinator client.
use macc_core::supervisor::live::{SupervisorLive, SupervisorWorkKind};
use macc_core::ProjectPaths;
use serde_json::Value;
/// Keep the action on screen even when the previous diagnosis is several pages.
pub(crate) fn compact(reason: &str, limit: usize) -> String {
    let line = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = line.char_indices().nth(limit) {
        format!("{}…", &line[..end])
    } else {
        line
    }
}

/// Keep the residual locations instead of truncating the last path behind
/// the backup ref or an older diagnosis. The full report includes both refs.
fn refusal(reason: &str, limit: usize) -> String {
    if let Some((_, paths)) = reason.split_once("has unresolved paths ") {
        let residual = paths
            .split(". Work preserved at ")
            .next()
            .unwrap_or(paths)
            .split(". Partial resolution saved at ")
            .next()
            .unwrap_or(paths);
        return format!("Unresolved merge blocks · {residual}");
    }
    compact(reason, limit)
}

pub(crate) fn escalation(
    note: &macc_core::service::run_summary::SupervisorAnnotation,
    width: usize,
) -> Option<Vec<String>> {
    if note.status != "escalated" {
        return None;
    }
    let current = note.outcome.as_ref().unwrap_or(&note.diagnosis);
    let mut lines = vec![refusal(current, width.saturating_mul(2))];
    if let Some(action) = &note.next_action {
        lines.push(format!("Next: {action}"));
    }
    lines.push("Full report: macc supervisor report".into());
    if note.outcome.is_some() {
        lines.push(format!("Initial diagnosis: {}", note.diagnosis));
    }
    Some(lines)
}

pub fn status_strip(paths: &ProjectPaths) -> Option<String> {
    let value = std::fs::read(paths.root.join(".macc/state/supervisor-health.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    if let Some(startup) = value
        .as_ref()
        .filter(|v| v.pointer("/health/status").and_then(Value::as_str) == Some("starting"))
    {
        if macc_core::supervisor::live::process_running(paths) {
            let stage = startup["startup_stage"].as_str().unwrap_or("initializing");
            let detail = startup["detail"].as_str().unwrap_or_default();
            return Some(format!(
                "Supervisor: starting · {stage} · {}",
                compact(detail, 96)
            ));
        }
    }
    let live = macc_core::supervisor::live::load(paths);
    if live.is_none() && value.is_none() {
        return None;
    }
    let alive = live.as_ref().map_or_else(
        || macc_core::supervisor::live::process_running(paths),
        |l| l.running,
    );
    let status = if alive {
        value
            .as_ref()
            .and_then(|v| v.pointer("/health/status"))
            .and_then(Value::as_str)
            .unwrap_or("running")
    } else {
        "stopped"
    };
    if let Some(work) = live {
        return Some(work_status(status, &work));
    }
    let last = std::fs::read_to_string(paths.root.join(".macc/log/supervisor/latest.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let phase = last
        .as_ref()
        .and_then(|v| v.pointer("/intervention/status"))
        .and_then(Value::as_str)
        .unwrap_or("none");
    Some(format!(
        "Supervisor: {status} | last intervention: {phase} | macc supervisor report"
    ))
}

fn status_label(work: &SupervisorLive) -> &str {
    use macc_core::coordinator::decisions::ResumeImpact;
    match work.resume_impact {
        Some(ResumeImpact::Coordinator) => "start_blocked",
        Some(ResumeImpact::Worker) => "worker_blocked",
        None if work.status == "resume_ready" => "checks_passed",
        None => &work.status,
    }
}

fn work_status(health: &str, work: &SupervisorLive) -> String {
    if work.status == "resume_ready" && work.resume_impact.is_none() {
        return format!(
            "Supervisor: {health} | response checks passed · worker start unconfirmed · {}",
            work.subject()
        );
    }
    let label = if work.active {
        "active"
    } else if work.kind == SupervisorWorkKind::Repair {
        "last intervention"
    } else {
        "response status"
    };
    format!(
        "Supervisor: {health} | {label}: {} · {}",
        status_label(work),
        work.subject()
    )
}

/// The supervisor's intervention to show beside the live tasks, if any.
pub fn live(paths: &ProjectPaths, coordinator_running: bool) -> Option<SupervisorLive> {
    macc_core::supervisor::live::load(paths).filter(|live| live.visible(coordinator_running))
}

/// Worker-column label that sets the row apart from coordinator workers.
pub const WORKER_LABEL: &str = "SUPERVISOR";

pub(crate) fn elapsed_label(since: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> String {
    let Some(start) = since.and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok()) else {
        return "-".into();
    };
    let seconds = now.signed_duration_since(start).num_seconds().max(0);
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        _ => format!("{}h{:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

/// Cells of the supervisor row, in the LIVE TASKS column order:
/// health, worker, task, status, tool, model, effort, age, phase age, heartbeat.
pub fn row_cells(live: &SupervisorLive, now: chrono::DateTime<chrono::Utc>) -> [String; 10] {
    let marker = if live.active {
        "● SUP"
    } else if live.status == "recovered" {
        "✓ SUP"
    } else {
        "▲ SUP"
    };
    [
        marker.into(),
        WORKER_LABEL.into(),
        live.subject(),
        status_label(live).into(),
        live.tool.clone().unwrap_or_else(|| "-".into()),
        live.model.clone().unwrap_or_else(|| "-".into()),
        live.effort.clone().unwrap_or_else(|| "-".into()),
        elapsed_label(live.started_at.as_deref(), now),
        elapsed_label(live.phase_started_at.as_deref(), now),
        elapsed_label(live.last_heartbeat.as_deref(), now),
    ]
}

/// Whether a detail line is ordinary, a problem, or the step to take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailKind {
    Info,
    Problem,
    Action,
}

/// Labelled lines for the detail pane while the supervisor row is shown.
pub fn detail(
    live: &SupervisorLive,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<(&'static str, String, DetailKind)> {
    let mut lines = vec![(
        "Supervisor: ",
        if live.kind == SupervisorWorkKind::Response {
            format!(
                "response {} - attempt {} (not a coordinator task)",
                live.job_id.as_deref().unwrap_or("pending"),
                live.attempt
            )
        } else {
            format!(
                "{} — attempt {} on incident {} (not a coordinator task)",
                if live.active {
                    "intervention in progress"
                } else if live.status == "recovered" {
                    "intervention complete"
                } else {
                    "intervention needs attention"
                },
                live.attempt,
                live.incident_id
            )
        },
        DetailKind::Info,
    )];
    if live.kind == SupervisorWorkKind::Response {
        if let Some(plan) = &live.plan_id {
            let run = live
                .resume_run_id
                .as_ref()
                .map(|id| format!(" · run {id}"))
                .unwrap_or_default();
            lines.push(("Plan:       ", format!("{plan}{run}"), DetailKind::Info));
        }
    }
    if let Some(notice) = &live.cleanup_notice {
        lines.push(("Worktree:   ", notice.clone(), DetailKind::Info));
    }
    let mut scope = if live.task_ids.is_empty() {
        "root task not identified yet".to_string()
    } else {
        live.task_ids.join(", ")
    };
    if let Some(tool) = &live.tool {
        scope.push_str(&format!("   Tool: {tool}"));
    }
    if let Some(branch) = &live.target_branch {
        scope.push_str(&format!("   Publishes to: {branch}"));
    }
    lines.push((
        if live.kind == SupervisorWorkKind::Response {
            "Responding: "
        } else {
            "Repairing:  "
        },
        scope,
        DetailKind::Info,
    ));
    lines.push((
        "Phase:      ",
        format!(
            "{} for {}   Total: {}",
            live.status,
            elapsed_label(live.phase_started_at.as_deref(), now),
            elapsed_label(live.started_at.as_deref(), now)
        ),
        DetailKind::Info,
    ));
    if let Some(activity) = &live.activity {
        lines.push(("Doing:      ", activity.clone(), DetailKind::Info));
    }
    if live.kind == SupervisorWorkKind::Response {
        for (label, timestamp) in [
            ("AI started: ", live.spawned_at.as_ref()),
            ("Prompt sent:", live.prompt_delivered_at.as_ref()),
            ("Heartbeat:  ", live.last_heartbeat.as_ref()),
        ] {
            if let Some(timestamp) = timestamp {
                lines.push((label, timestamp.clone(), DetailKind::Info));
            }
        }
        lines.push((
            "Notice:     ",
            "Heartbeat is process liveness, not proof of progress or success".into(),
            DetailKind::Info,
        ));
    }
    if let Some(reason) = &live.reason {
        let reason = if live.status == "escalated" {
            refusal(reason, 180)
        } else {
            reason.clone()
        };
        lines.push(("Reason:     ", reason, DetailKind::Problem));
    }
    if let Some(next) = &live.next_action {
        lines.push(("Next:       ", next.clone(), DetailKind::Action));
    }
    if let Some(diagnosis) = &live.diagnosis {
        lines.push(("Diagnosis:  ", diagnosis.clone(), DetailKind::Info));
    }
    if let Some(first) = live.findings.first() {
        lines.push((
            "MACC:       ",
            format!(
                "{} finding(s), all in `macc supervisor report`. First: {first}",
                live.findings.len()
            ),
            DetailKind::Info,
        ));
    }
    if let Some(logs) = &live.log_dir {
        lines.push(("Logs:       ", logs.clone(), DetailKind::Info));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(active: bool) -> SupervisorLive {
        SupervisorLive {
            kind: SupervisorWorkKind::Repair,
            job_id: None,
            plan_id: None,
            spawned_at: None,
            prompt_delivered_at: None,
            last_heartbeat: None,
            running: true,
            active,
            status: if active { "validating" } else { "escalated" }.into(),
            attempt: 1,
            incident_id: "run-1-2".into(),
            resume_run_id: None,
            resume_impact: None,
            task_ids: vec!["WEB-BFF-002".into()],
            tool: Some("claude".into()),
            model: Some("review-model".into()),
            effort: Some("high".into()),
            activity: active.then(|| "Validation 3/5: pnpm run test".into()),
            started_at: Some("2026-10-12T02:00:00Z".into()),
            phase_started_at: Some("2026-10-12T02:17:00Z".into()),
            diagnosis: Some("scope gap".into()),
            reason: (!active).then(|| "Validation failed: pnpm run test".into()),
            next_action: (!active).then(|| "Fix the failing command".into()),
            target_branch: Some("feat/p0p1".into()),
            worktree: None,
            cleanup_notice: None,
            log_dir: None,
            findings: vec!["Improve X".into(), "Improve Y".into()],
        }
    }
    fn now() -> chrono::DateTime<chrono::Utc> {
        "2026-10-12T02:21:30Z".parse().unwrap()
    }

    #[test]
    fn checkout_stage_is_only_shown_while_the_supervisor_is_alive() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(tmp.path());
        let owner = macc_core::supervisor::instance::Owner::acquire(&paths.root).unwrap();
        std::fs::write(paths.root.join(".macc/state/supervisor-health.json"),r#"{"health":{"status":"starting"},"startup_stage":"checkout","detail":"Creating Git worktree supervisor-01"}"#).unwrap();
        let strip = status_strip(&paths).unwrap();
        assert!(strip.contains("starting · checkout") && strip.contains("supervisor-01"));
        drop(owner);
        let stopped = status_strip(&paths).unwrap();
        assert!(stopped.contains("stopped") && !stopped.contains("checkout"));
    }

    #[test]
    fn process_health_is_distinct_from_past_interventions() {
        let line = work_status("healthy", &sample(false));
        assert!(line.starts_with("Supervisor: healthy | last intervention: escalated"));
        assert!(work_status("running", &sample(true)).contains("active: validating"));
    }

    #[test]
    fn row_is_labelled_as_supervisor_work_with_phase_and_elapsed_times() {
        let cells = row_cells(&sample(true), now());
        assert_eq!(cells[0], "● SUP");
        assert_eq!(cells[1], "SUPERVISOR");
        assert_eq!(cells[2], "repair WEB-BFF-002");
        assert_eq!(cells[3], "validating");
        assert_eq!(&cells[4..7], &["claude", "review-model", "high"]);
        assert_eq!(cells[7], "21m");
        assert_eq!(cells[8], "4m");
        assert_eq!(cells[9], "-");
        let mut repair = sample(true);
        repair.last_heartbeat = Some("2026-10-12T02:21:28Z".into());
        assert_eq!(row_cells(&repair, now())[9], "2s");
        assert_eq!(row_cells(&sample(false), now())[0], "▲ SUP");
    }

    #[test]
    fn completed_intervention_shows_why_the_slot_was_retained() {
        let mut live = sample(false);
        live.status = "recovered".into();
        let notice = r#"supervisor-01 retained · untracked file ".codex/config.toml""#;
        live.cleanup_notice = Some(notice.into());
        assert!(detail(&live, now())
            .iter()
            .any(|(_, text, _)| text == notice));
    }

    #[test]
    fn detail_shows_the_current_step_while_active() {
        let lines = detail(&sample(true), now());
        assert!(lines[0].1.contains("not a coordinator task"));
        assert!(lines[1]
            .1
            .contains("WEB-BFF-002   Tool: claude   Publishes to: feat/p0p1"));
        assert!(lines
            .iter()
            .any(|(label, text, _)| *label == "Doing:      "
                && text == "Validation 3/5: pnpm run test"));
        assert!(!lines
            .iter()
            .any(|(_, _, kind)| *kind == DetailKind::Problem));
    }

    #[test]
    fn detail_shows_reason_next_step_and_findings_when_waiting() {
        let lines = detail(&sample(false), now());
        assert!(lines.contains(&(
            "Reason:     ",
            "Validation failed: pnpm run test".to_string(),
            DetailKind::Problem
        )));
        assert!(lines.contains(&(
            "Next:       ",
            "Fix the failing command".to_string(),
            DetailKind::Action
        )));
        assert!(lines
            .iter()
            .any(|(_, text, _)| text.starts_with("2 finding(s)") && text.ends_with("Improve X")));
    }

    #[test]
    fn response_row_exposes_delivery_and_observed_heartbeat_without_claiming_repair() {
        let mut live = sample(true);
        live.kind = SupervisorWorkKind::Response;
        live.job_id = Some("job-1".into());
        live.status = "analyzing".into();
        live.last_heartbeat = Some("2026-10-12T02:21:25Z".into());
        live.spawned_at = Some("2026-10-12T02:17:00Z".into());
        live.prompt_delivered_at = Some("2026-10-12T02:17:01Z".into());
        let cells = row_cells(&live, now());
        assert_eq!(cells[2], "response WEB-BFF-002");
        assert_eq!(cells[9], "5s");
        let lines = detail(&live, now());
        assert!(lines[0].1.contains("response job-1"));
        assert!(lines.iter().any(|(label, _, _)| *label == "Prompt sent:"));
        assert!(lines
            .iter()
            .any(|(_, text, _)| text.contains("not proof of progress")));
        assert!(!lines.iter().any(|(label, _, _)| *label == "Repairing:  "));
    }

    #[test]
    fn resume_ready_only_confirms_response_checks() {
        let mut work = sample(false);
        work.kind = SupervisorWorkKind::Response;
        work.status = "resume_ready".into();
        assert_eq!(row_cells(&work, now())[3], "checks_passed");
        let text = work_status("blocked", &work);
        assert!(text.contains("blocked") && text.contains("worker start unconfirmed"));
    }

    #[test]
    fn response_status_distinguishes_launch_scope_and_unknown_history() {
        use macc_core::coordinator::decisions::ResumeImpact;
        let mut live = sample(false);
        live.kind = SupervisorWorkKind::Response;
        live.status = "resume_blocked".into();
        live.plan_id = Some("plan-a".into());
        live.resume_run_id = Some("run-a".into());
        for (impact, label) in [
            (None, "resume_blocked"),
            (Some(ResumeImpact::Coordinator), "start_blocked"),
            (Some(ResumeImpact::Worker), "worker_blocked"),
        ] {
            live.resume_impact = impact;
            assert_eq!(row_cells(&live, now())[3], label);
            assert!(work_status("healthy", &live).contains(label));
            assert!(detail(&live, now())
                .iter()
                .any(|(_, line, _)| line == "plan-a · run run-a"));
        }
    }

    #[test]
    fn elapsed_label_scales_and_tolerates_missing_times() {
        assert_eq!(elapsed_label(Some("2026-10-12T02:21:00Z"), now()), "30s");
        assert_eq!(elapsed_label(Some("2026-10-12T01:16:30Z"), now()), "1h05m");
        assert_eq!(elapsed_label(None, now()), "-");
    }
}

#[test]
fn conflict_locations_survive_narrow_summary_without_the_long_backup_ref() {
    let reason="Validation error: MACC-REPAIR-CONFLICT: handoff has unresolved paths docs/mobile.md:309 (1 unresolved). Partial resolution saved at refs/macc/handoff/xyz. Work preserved at refs/macc/recovery/original";
    let shown = refusal(reason, 25);
    assert!(shown.contains("docs/mobile.md:309 (1 unresolved)"));
    assert!(!shown.contains("refs/macc"));
}
