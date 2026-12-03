//! Explicit acceptance of a supervisor's versioned consequence proposal.
use super::{interaction::Control, *};

impl Center {
    pub(super) fn is_supervisor_proposal_request(&self) -> bool {
        self.current.as_ref().is_some_and(|decision| {
            decision.request.kind == "decision"
                && decision
                    .request
                    .topic
                    .as_deref()
                    .is_some_and(|topic| topic.starts_with("supervisor-response:"))
        })
    }

    fn supervisor_proposal_binding(&self) -> Option<String> {
        let decision = self.current.as_ref()?;
        self.supervisor_proposal()?;
        Some(json!([decision.id, decision.version, decision.request]).to_string())
    }

    fn supervisor_proposal_is_current(&self) -> bool {
        self.current.as_ref().is_some_and(|decision| {
            self.can_respond(decision)
                && self.list().iter().any(|fresh| {
                    fresh.id == decision.id
                        && fresh.version == decision.version
                        && fresh.status == decision.status
                        && json!(fresh.request) == json!(decision.request)
                })
        })
    }

    pub(super) fn supervisor_approval_ready(&self) -> bool {
        let Some(decision) = self.current.as_ref() else {
            return false;
        };
        let draft = self
            .drafts
            .get(&Self::key(decision))
            .cloned()
            .unwrap_or_default();
        if draft.answer_mode() == dm::AnswerMode::Custom
            || draft.outcome != dm::AnswerOutcome::Answer
            || decision
                .request
                .options
                .get(draft.option.wrapping_sub(1))
                .is_none_or(|option| option.id != "apply")
        {
            return true;
        }
        self.supervisor_proposal_is_current()
            && self
                .supervisor_proposal_binding()
                .is_some_and(|binding| draft.supervisor_proposal_binding.as_ref() == Some(&binding))
            && self
                .supervisor_proposal()
                .is_some_and(|(_, proposal)| draft.apply_patch == proposal.patch.is_some())
    }

    pub(super) fn supervisor_proposal(&self) -> Option<(usize, dm::SupervisorResponseProposal)> {
        let decision = self.current.as_ref()?;
        let topic = decision.request.topic.as_deref()?;
        if decision.request.kind != "decision"
            || !topic.starts_with("supervisor-response:")
            || topic == "supervisor-response:"
        {
            return None;
        }
        if decision
            .request
            .options
            .iter()
            .filter(|o| o.id == "apply")
            .count()
            != 1
        {
            return None;
        }
        let index = decision
            .request
            .options
            .iter()
            .position(|o| o.id == "apply")?;
        let context: Value = serde_json::from_str(&decision.request.context).ok()?;
        let source = &context["source_decision"];
        if source["id"].as_str().is_none_or(|id| id.trim().is_empty())
            || source["version"].as_u64().is_none_or(|v| v == 0)
            || context["original_response"]["text"].as_str().is_none()
        {
            return None;
        }
        let proposal: dm::SupervisorResponseProposal =
            serde_json::from_value(context["proposal"].clone()).ok()?;
        if proposal.acknowledgement.trim().is_empty()
            || proposal.interpretation.trim().is_empty()
            || proposal.patch.as_ref() != decision.request.patch_for(Some("apply"))
            || !matches!(
                proposal.action,
                dm::SupervisorResponseAction::Context | dm::SupervisorResponseAction::Replan
            )
            || (proposal.action == dm::SupervisorResponseAction::Replan) != proposal.patch.is_some()
            || proposal.action != dm::SupervisorResponseAction::Replan
                && !proposal.deferred_verifications.is_empty()
            || proposal.deferred_verifications.iter().any(|verification| {
                verification.task_id.trim().is_empty()
                    || verification.source_task_id.trim().is_empty()
                    || verification.criteria.is_empty()
                    || verification
                        .criteria
                        .iter()
                        .any(|criterion| criterion.trim().is_empty())
            })
        {
            return None;
        }
        if proposal.configuration.as_ref().is_some_and(|config| {
            config.expected_revision.trim().is_empty()
                || config.changes.is_empty()
                || config.changes.keys().any(|key| !key.starts_with('/'))
        }) {
            return None;
        }
        Some((index + 1, proposal))
    }

    pub(super) fn supervisor_proposal_preview(&self) -> Option<String> {
        let decision = self.current.as_ref()?;
        let (_, proposal) = self.supervisor_proposal()?;
        let context: Value = serde_json::from_str(&decision.request.context).ok()?;
        let patch_summary = proposal.patch.as_ref().map_or_else(
            || "No task-plan patch.".into(),
            |patch| patch.describe().join("\n"),
        );
        let configuration_summary = proposal.configuration.as_ref().map_or_else(
            || "No configuration changes.".into(),
            |config| {
                format!(
                    "Configuration expected revision: {}\n{}",
                    config.expected_revision,
                    serde_json::to_string_pretty(&config.changes).unwrap_or_default()
                )
            },
        );
        Some(format!(
            "EXACT SUPERVISOR PROPOSAL\nRequest {} | Version {}\n{}\n{}\n{}\n{}Exact proposal JSON:\n{}\nOriginal response (unchanged):\n{}",
            decision.id,
            decision.version,
            proposal.interpretation,
            patch_summary,
            configuration_summary,
            if proposal.patch.is_none() && proposal.configuration.is_none() {
                "No plan or configuration changes. No verification is marked successful.\n"
            } else { "" },
            serde_json::to_string_pretty(&context["proposal"]).ok()?,
            context["original_response"]["text"].as_str()?,
        ))
    }

    pub(super) fn review_supervisor_proposal(&mut self) {
        if self.supervisor_proposal().is_none()
            || !self.current.as_ref().is_some_and(|d| self.can_respond(d))
        {
            return;
        }
        self.reviewing_supervisor_proposal = true;
        self.reviewing_patch = true;
        self.patch_accept = false;
        self.scroll = 0;
    }

    pub(super) fn accept_supervisor_proposal(&mut self) {
        let Some((option, proposal)) = self.supervisor_proposal() else {
            self.message = "The complete proposal cannot be verified. Refresh before approving; your draft is kept.".into();
            return;
        };
        if !self.supervisor_proposal_is_current() {
            self.message = "The proposal changed. Review the current request before approving it; your draft is kept.".into();
            return;
        }
        let binding = self.supervisor_proposal_binding();
        let decision = self.current.as_ref().unwrap();
        let draft = self.drafts.entry(Self::key(decision)).or_default();
        draft.response_mode = Some(dm::AnswerMode::Structured);
        draft.option = option;
        draft.apply_patch = proposal.patch.is_some();
        draft.supervisor_proposal_binding = binding;
        draft.advisory = false;
        draft.outcome = dm::AnswerOutcome::Answer;
        draft.effects = dm::AnswerEffects::Auto;
        for field in [dm::RESPONSE_MODE, "performed", "result"] {
            draft.fields.remove(field);
        }
        self.advanced_fields = false;
        self.message = "Exact proposal selected for approval. Send records your approval under MACC policy; no changes have been applied yet.".into();
        self.focus_control(Control::Send);
        self.save_drafts();
    }
}
