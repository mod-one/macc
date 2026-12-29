//! An answer may affect several tasks. Each review keeps the response and
//! attempt that issued its token, independent of the currently pinned job.
use super::*;
use crate::{checkpoint_review::CheckpointReview, state::AppState};

#[derive(Clone)]
pub(crate) struct ReviewTarget {
    pub job: String,
    pub item: dm::ResponseResume,
}

impl Center {
    pub(crate) fn retained_reviews(&self) -> Vec<ReviewTarget> {
        self.reviews_for(None)
    }

    fn reviews_for(&self, decision: Option<&dm::Decision>) -> Vec<ReviewTarget> {
        let Some(snapshot) = &self.snapshot else {
            return Vec::new();
        };
        let mut targets = Vec::new();
        for job in snapshot["supervisor_responses"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if !matches!(job["status"].as_str(), Some("applied" | "no_change"))
                || snapshot["plan"]["id"]
                    .as_str()
                    .is_some_and(|id| job["plan_id"] != id)
                || decision.is_some_and(|d| !Self::matches_delivery(job, d))
            {
                continue;
            }
            let Some(id) = job["id"].as_str().filter(|id| !id.is_empty()) else {
                continue;
            };
            for row in job["resume"].as_array().into_iter().flatten() {
                if row["status"] != "needs_review" || row["plan_id"] != job["plan_id"] {
                    continue;
                }
                if let Ok(item) = serde_json::from_value::<dm::ResponseResume>(row.clone()) {
                    if item.review_binding().is_some() && !item.task_id.is_empty() {
                        targets.push(ReviewTarget {
                            job: id.into(),
                            item,
                        });
                    }
                }
            }
        }
        targets
    }

    pub(crate) fn selected_reviews(&self) -> Vec<ReviewTarget> {
        if self.feedback
            || self.quick_menu
            || self.actions.open
            || self.reviewing_patch
            || self.submitting
            || self.accepts_text()
        {
            return Vec::new();
        }
        self.current
            .as_ref()
            .filter(|d| d.resolution.is_some() && !self.can_respond(d))
            .map(|d| self.reviews_for(Some(d)))
            .unwrap_or_default()
    }
}

pub(crate) fn open_selected(state: &mut AppState) {
    let targets = state.decision_center.selected_reviews();
    match targets.as_slice() {
        [] => {}
        [one] => CheckpointReview::open_response(state, one.clone()),
        [first, ..] => {
            // Require explicit task selection for a multi-worker answer.
            state.decision_center.open = false;
            crate::navigation::Destination::Inbox.open(state);
            state.inbox_section = crate::inbox::Section::Reviews;
            state.inspector_index = state
                .decision_center
                .retained_reviews()
                .iter()
                .position(|t| t.job == first.job && t.item == first.item)
                .unwrap_or_default();
        }
    }
}

#[test]
fn multiple_targets_require_selection_and_exclude_foreign_and_unbound_rows() {
    use crate::{handle_key, workspace_tests::fixture};
    let (_dir, mut state) = fixture();
    let mut center = super::tests::center("never_ask");
    let decision = center.current.as_mut().unwrap();
    decision.status = "resolved".into();
    decision.version = 2;
    decision.resolution = Some(
        serde_json::from_value(json!({
            "text":"Keep work","actor":"Human","origin":"operator","policy_digest":"policy",
            "recorded_at":"now","selected_option_id":null,"answered_version":1
        }))
        .unwrap(),
    );
    let row = |id: &str| {
        json!({"plan_id":"p","task_id":id,"graph_version":1,
        "status":"needs_review","checkpoint_id":format!("checkpoint-{id}"),"review_sha256":format!("digest-{id}")})
    };
    center.snapshot = Some(json!({
        "plan":{"id":"p"},"decisions":[decision],
        "supervisor_responses":[
            {"id":"foreign","plan_id":"other","decision_id":"q","status":"applied","answer_version":2,"resume":[row("wrong")]},
            {"id":"other","plan_id":"p","decision_id":"other","status":"applied","answer_version":2,"resume":[row("other")]},
            {"id":"selected","plan_id":"p","decision_id":"q","status":"applied","answer_version":2,"resume":[
                row("A"),{"plan_id":"p","task_id":"missing","graph_version":1,"status":"needs_review"},row("B")
            ]}
        ]
    }));
    assert_eq!(center.selected_reviews().len(), 2);
    state.decision_center = center;
    handle_key(&mut state, KeyCode::Char('r'));
    assert_eq!(state.inbox_section, crate::inbox::Section::Reviews);
    assert_eq!(state.inspector_index, 1);
    assert!(state.checkpoint_review.is_none());
    handle_key(&mut state, KeyCode::Down);
    handle_key(&mut state, KeyCode::Enter);
    let review = state.checkpoint_review.as_ref().unwrap();
    assert_eq!(review.id, "checkpoint-B");
    assert_eq!(review.sha, "digest-B");
    assert_eq!(review.response.as_ref().unwrap().job, "selected");
}
