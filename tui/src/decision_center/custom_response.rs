//! Neutral drafts and explicit transitions into structured answers.
use super::{interaction::Control, *};

const DEFER_TEXT: &str = "Use the current configuration. Defer the checks that cannot be performed, keep them as future verification obligations, produce a report and continue the implementation work that is possible. Do not mark deferred checks as passed.";

impl Draft {
    pub(super) fn effective_instruction_scope(&self) -> dm::InstructionScope {
        if self.answer_mode() == dm::AnswerMode::Custom {
            self.instruction_scope
        } else {
            dm::InstructionScope::Task
        }
    }
    pub(super) fn answer_mode(&self) -> dm::AnswerMode {
        self.response_mode.unwrap_or_else(|| {
            if self.option > 0
                || self
                    .fields
                    .get(dm::RESPONSE_MODE)
                    .is_some_and(|v| v != "custom")
            {
                dm::AnswerMode::Structured
            } else {
                dm::AnswerMode::Custom
            }
        })
    }

    pub(super) fn make_custom(&mut self) {
        self.response_mode = Some(dm::AnswerMode::Custom);
        self.option = 0;
        self.fields.clear();
        self.apply_patch = false;
        self.supervisor_proposal_binding = None;
        self.advisory = false;
        self.outcome = dm::AnswerOutcome::Answer;
    }
}

impl Center {
    pub(super) fn is_custom(&self) -> bool {
        self.current
            .as_ref()
            .and_then(|d| self.drafts.get(&Self::key(d)))
            .is_none_or(|draft| draft.answer_mode() == dm::AnswerMode::Custom)
    }

    pub(super) fn defer_verification(&mut self) {
        if let Some(d) = &self.current {
            let draft = self.drafts.entry(Self::key(d)).or_default();
            draft.make_custom();
            draft.effects = dm::AnswerEffects::Replan;
            if draft.text.is_empty() {
                draft.text = DEFER_TEXT.into();
                draft.cursors.insert("__text".into(), draft.text.len());
            }
            self.message = "Plan revision requested. Your text is preserved; review it before Send. Deferred checks remain obligations, not passed checks.".into();
            self.advanced_fields = false;
            self.focus_control(Control::Note);
        }
    }
}
