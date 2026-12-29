//! Keep the current resume action visible above the original coordinator stop.
use super::*;

pub(super) fn prepend(
    summary: Option<&macc_core::service::run_summary::CoordinatorRunSummary>,
    area: Rect,
    logs_lines: &mut Vec<Line<'_>>,
) -> Option<&'static str> {
    let theme = theme();
    // The pinned row reports project activity and can belong to a different
    // plan. Only the stop's own response can replace its original advice.
    let summary = summary?;
    let item = summary.resume_blocker.as_ref().filter(|item| {
        summary.plan_id.as_ref() == Some(&item.plan_id)
            && summary.task_id.as_ref() == Some(&item.task_id)
            && summary.run_id == item.run_id
            && summary.epoch == item.epoch
            && matches!(
                summary.status.as_str(),
                "failed" | "blocked" | "paused" | "crashed"
            )
    })?;
    let coordinator = item.impact == macc_core::coordinator::decisions::ResumeImpact::Coordinator;
    let compact = area.height < 9 || area.width < 85;
    let width = usize::from(area.width.saturating_sub(3));
    let action = if item.needs_review {
        "Review retained diff in Inbox"
    } else {
        "Inspect response in Inbox"
    };
    if compact {
        logs_lines.push(Line::styled(
            format!(
                "{} · {action}",
                ui::truncate_middle(&item.task_id, width.saturating_sub(action.len() + 3))
            ),
            Style::default().fg(theme.warn),
        ));
        logs_lines.push(Line::from(crate::supervisor::compact(&item.reason, width)));
    } else {
        let scope = format!(
            "{} · plan {} · response {}",
            item.task_id, item.plan_id, item.job_id
        );
        logs_lines.push(Line::styled(
            ui::truncate_middle(&scope, width),
            Style::default().fg(theme.warn),
        ));
        logs_lines.push(Line::from(crate::supervisor::compact(
            &item.reason,
            width * 2,
        )));
        logs_lines.push(Line::from(format!("Next: {action}")));
    }
    logs_lines.push(Line::styled(
        "Original coordinator stop",
        Style::default().fg(theme.muted),
    ));
    Some(if coordinator {
        "LAST RESULT · Coordinator start blocked"
    } else {
        "LAST RESULT · Worker only"
    })
}
