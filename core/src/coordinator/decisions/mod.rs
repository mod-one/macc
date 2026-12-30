//! Durable decision/graph authority; coordinator state and files are projections.
mod analytics;
mod approvals;
mod backup;
pub use backup::*;
mod compliance;
mod correction;
pub(crate) use correction::recover_objection;
mod context;
pub(crate) use context::operator_evidence;
mod repair_context;
pub use compliance::{
    review_compliance_for_task, ComplianceFinding, ReviewComplianceBlock, COMPLIANCE_BLOCK_KEY,
};
pub use repair_context::{IntegratedRepair, RepairBinding, REPAIR_HANDOFF_CODE};
mod delegation;
mod diagnostic;
pub(crate) use delegation::verified as verified_delegated_gates;
pub use diagnostic::DiagnosticDelivery;
mod context_budget;
mod context_render;
mod context_sources;
pub use context_budget::{context_budget, ContextBudget, CONTEXT_BUDGET_CODE};
mod context_identity;
pub(crate) use context_identity::validate as validate_context_identity;
mod effects;
mod target_publication;
pub(crate) use target_publication::replay_approved_publications;
pub use target_publication::{recover_target_publications, TargetEdit, TargetPublication};
mod file_review;
mod graph;
mod qualification;
pub use file_review::FileReview;
pub(crate) use graph::contract as task_contract;
mod intake;
mod investigation;
mod observed_condition;
pub use intake::validate_initial_requests;
mod projection_git;
pub(crate) use projection_git::{reference_source, PublishedPrd};
mod projection_write;
mod promotion;
pub(crate) use promotion::{guard_prd_promotion, promotion_destination};
mod interaction;
mod project_instructions;
mod response;
mod supervision;
pub mod watchdog;
pub use interaction::EvidencePermission;
pub use project_instructions::{InstructionScope, ProjectInstruction, ProjectInstructionPlan};
pub use response::{intervention_response, InterventionResponse, RESPONSE_MODE};
pub use supervision::*;
mod lifecycle;
mod model;
pub use effects::effects_challenge;
pub use lifecycle::{revision_challenge, withdraw_challenge};
mod broker;
mod operations;
mod operator;
mod owner_question;
pub use broker::{ApprovalTicket, BrokerConfig};
pub use operator::OperatorIntent;
pub use owner_question::OwnerQuestion;
pub use secure::broker_available;
mod presentation;
mod reconciliation;
mod refresh;
mod runtime;
mod source_recovery;
pub(super) use source_recovery::agent_control_component;
pub use source_recovery::RepairPublication;
mod waiting;
pub(crate) use waiting::{check_unblock_owner, pending_owned_intervention};
pub(crate) use waiting::{clear_inherited_refresh, record_refresh_failure};
pub use waiting::{
    gate_revision, human_wait_count, pending_for_task, refresh_waits, PendingDecision,
};
mod secure;
mod service;
mod store;
mod transport;
pub use reconciliation::{ArchiveConflict, ArchiveReview, MergeSide};
mod triage;
pub use approvals::{approval_challenge, approval_ledger_for_project};
pub use investigation::{evidence_digest, FactEvidence};
pub use model::*;
pub use presentation::graph_diff;
pub use runtime::*;
pub use secure::{
    answer_challenge, graph_challenge, mutation_challenge, operation_challenge, revoke_challenge,
    Attestation, AttestationBody, TrustRegistry,
};
pub use service::*;
pub use store::{digest, Store};
pub use transport::{Archive, SignedArchive};

pub fn error(message: impl Into<String>) -> crate::MaccError {
    crate::MaccError::Validation(format!("Decision control: {}", message.into()))
}

#[cfg(test)]
#[path = "tests_delegation.rs"]
mod delegation_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod tests_context_budget;

#[cfg(test)]
mod tests_diagnostic;

#[cfg(test)]
mod tests_response_wait;

#[cfg(test)]
mod tests_idempotence;
