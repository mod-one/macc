//! Who can resolve a condition is independent from who establishes the proof.
use super::{error, Category};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionActor {
    Human,
    External,
    Agent,
    HumanOrAgent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationMethod {
    Automatic,
    Quorum,
    RecordedDecision,
    ReviewBudget,
    Review,
    Manual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Classification {
    pub resolution: ResolutionActor,
    pub verification: VerificationMethod,
}

impl Category {
    pub fn classification(self) -> Classification {
        use ResolutionActor::*;
        use VerificationMethod::*;
        let (resolution, verification) = match self {
            Self::TechnicalCondition => (External, Automatic),
            Self::ExternalAction => (Human, Manual),
            Self::HumanApproval => (Human, Quorum),
            Self::ReviewCorrection => (Agent, Review),
        };
        Classification {
            resolution,
            verification,
        }
    }
}

impl Classification {
    pub(crate) fn validate(self, category: Category) -> crate::Result<()> {
        use VerificationMethod::*;
        let valid = match category {
            Category::TechnicalCondition => self.verification == Automatic,
            Category::ExternalAction => {
                self.verification == Manual
                    || (self.verification == RecordedDecision
                        && self.resolution == ResolutionActor::Human)
            }
            Category::HumanApproval => self == category.classification(),
            Category::ReviewCorrection => {
                self.verification == Review
                    && matches!(
                        self.resolution,
                        ResolutionActor::Agent | ResolutionActor::HumanOrAgent
                    )
            }
        };
        if !valid {
            return Err(error(
                "Classification cannot replace the native verification method",
            ));
        }
        Ok(())
    }
}

impl std::fmt::Display for Classification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let actor = match self.resolution {
            ResolutionActor::Human => "human",
            ResolutionActor::External => "external",
            ResolutionActor::Agent => "agent",
            ResolutionActor::HumanOrAgent => "human or agent",
        };
        let proof = match self.verification {
            VerificationMethod::Automatic => "automatic",
            VerificationMethod::Quorum => "quorum",
            VerificationMethod::RecordedDecision => "recorded decision",
            VerificationMethod::ReviewBudget => "review budget",
            VerificationMethod::Review => "review",
            VerificationMethod::Manual => "manual",
        };
        write!(f, "resolve {actor} · verify {proof}")
    }
}

impl crate::coordinator::model::Task {
    /// Fallback for native waits which have no supervisor-authored dossier.
    /// The controlling workflow remains authoritative for release.
    pub fn native_blocker_classification(&self) -> Option<Classification> {
        use crate::coordinator::phase_diagnostics;
        use ResolutionActor::*;
        use VerificationMethod::*;
        if !matches!(
            self.state.as_str(),
            "blocked" | "failed" | "changes_requested" | "pending_approval"
        ) {
            return None;
        }
        let (resolution, verification) =
            if self.is_human_approval_gate() || self.state == "pending_approval" {
                (Human, Quorum)
            } else if self.task_runtime.last_error_origin.as_deref() == Some("review_budget") {
                (Human, ReviewBudget)
            } else if phase_diagnostics::decision_wait_id(self).is_some()
                || phase_diagnostics::compliance_block(self).is_some_and(|b| b.needs_human_review())
            {
                (Human, RecordedDecision)
            } else if self.state == "changes_requested"
                || phase_diagnostics::compliance_block(self).is_some()
            {
                (Agent, Review)
            } else if self.blocked_on_external.is_some() {
                (External, Manual)
            } else {
                (HumanOrAgent, Manual)
            };
        Some(Classification {
            resolution,
            verification,
        })
    }
}
