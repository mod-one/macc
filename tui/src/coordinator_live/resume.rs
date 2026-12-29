//! Keep the current resume action visible above the original coordinator stop.
use super::*;
use macc_core::{
    coordinator::decisions::{ResumeImpact, UnlinkedResume},
    service::run_summary::CoordinatorRunSummary,
};

fn unlinked(summary: &CoordinatorRunSummary) -> impl Iterator<Item = &UnlinkedResume> {
    summary.unlinked_responses.iter().filter(|item| {
        !item.plan_id.is_empty()
            && !item.task_id.is_empty()
            && summary.plan_id.as_ref() == Some(&item.plan_id)
            && summary.task_id.as_ref() == Some(&item.task_id)
            && matches!(
                summary.status.as_str(),
                "failed" | "blocked" | "paused" | "crashed"
            )
    })
}

pub(crate) fn has_unlinked(state: &AppState) -> bool {
    !state.is_coordinator_running()
        && state
            .coordinator_run_summary
            .as_ref()
            .is_some_and(|summary| unlinked(summary).next().is_some())
}

fn scope(impact: ResumeImpact) -> &'static str {
    match impact {
        ResumeImpact::Coordinator => "Coordinator start blocked",
        ResumeImpact::Worker => "Worker only",
    }
}

/// Read the same summary as the card, never the project-wide supervisor row.
pub(crate) fn inspect_unlinked(state: &mut AppState) {
    if !has_unlinked(state) {
        return;
    }
    let mut detail = String::from(
        "Unlinked responses\nNo recorded origin. These checks cannot be attributed to the displayed stop.",
    );
    for item in state.coordinator_run_summary.iter().flat_map(unlinked) {
        detail.push_str(&format!(
            "\n\n{} · {} · {}\nPlan: {}\nResponse: {}\n",
            item.task_id,
            scope(item.impact),
            item.status,
            item.plan_id,
            item.job_id
        ));
        if let Some(at) = &item.checked_at {
            detail.push_str(&format!("Checked: {at}\n"));
        }
        if let Some(id) = &item.checkpoint_id {
            detail.push_str(&format!("Checkpoint: {id}\n"));
        }
        detail.push_str(&item.reason);
        if item.status == "needs_review" {
            detail.push_str("\n[Esc] Close > [I] Inbox > [4] Reviews > Enter");
        }
    }
    state.inspector_scroll = 0;
    state.coordinator_task_explain_popup = Some(detail);
}

pub(super) fn prepend(
    summary: Option<&CoordinatorRunSummary>,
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
    });
    let notice = unlinked(summary).next();
    let coordinator = item.is_some_and(|i| i.impact == ResumeImpact::Coordinator);
    let compact = area.height < 9 || area.width < 85;
    let width = usize::from(area.width.saturating_sub(3));
    if let Some(notice) = notice {
        let label = format!("[b] Unlinked response · {} · ", scope(notice.impact));
        logs_lines.push(Line::styled(
            format!(
                "{label}{}",
                ui::truncate_middle(&notice.task_id, width.saturating_sub(label.chars().count()))
            ),
            Style::default().fg(theme.warn),
        ));
        if item.is_none() {
            logs_lines.push(Line::from(crate::supervisor::compact(
                &notice.reason,
                width,
            )));
            logs_lines.push(Line::styled(
                "Original coordinator stop · historical advice",
                Style::default().fg(theme.muted),
            ));
        }
    }
    // Only the correlated case changes the title and suppresses old advice.
    let item = item?;
    let action = if item.needs_review {
        "[I] Inbox > [4] Reviews > Enter"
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
