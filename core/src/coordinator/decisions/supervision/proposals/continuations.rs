//! A custom reply replaces interpretation, not the approval of an old proposal.
use super::*;

impl Store {
    pub(super) fn has_supervisor_custom_continuation(
        &self,
        parent: &SupervisedResponse,
        child: &Decision,
    ) -> crate::Result<bool> {
        if !child.resolution.as_ref().is_some_and(|r| {
            r.response_mode.unwrap_or(AnswerMode::Custom) == AnswerMode::Custom && !r.advisory
        }) {
            return Ok(false);
        }
        let Some(next) = self
            .supervisor_responses()?
            .into_iter()
            .find(|r| r.decision_id == child.id && r.original.resolution == child.resolution)
        else {
            return Ok(false);
        };
        if next.plan_id != parent.plan_id
            || next.original.request != child.request
            || next.policy_digest != parent.policy_digest
            || next.original.request.topic.as_deref()
                != Some(format!("{PREFIX}{}", parent.id).as_str())
            || !(child.version == next.answer_version && child.status == "awaiting_supervisor"
                || child.version == next.answer_version + 1
                    && matches!(next.status.as_str(), "applied" | "no_change")
                    && matches!(child.status.as_str(), "resolved" | "blocked_external"))
        {
            return Err(error(
                "Custom continuation changed or is not bound to its native proposal",
            ));
        }
        self.project_instruction_ancestry(&next)?;
        Ok(true)
    }
}
