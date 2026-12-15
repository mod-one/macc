use super::*;

#[test]
fn applied_originating_plan_resumes_while_another_prd_is_pending_or_kept_blocked() {
    for keep_blocked in [false, true] {
        for stopped_instruction in [false, true] {
            let mut fixture = Fixture::prepared_queue(
                stopped_instruction,
                !stopped_instruction,
                dm::InstructionScope::Project,
                true,
            );
            if keep_blocked {
                let other = fixture
                    .store
                    .claim_supervisor_response("other-supervisor")
                    .unwrap()
                    .unwrap();
                assert_ne!(other.job.plan_id, fixture.plan.id);
                fixture
                    .store
                    .record_supervisor_delivery(
                        &other.job.id,
                        "other-supervisor",
                        "exact-future-prompt",
                    )
                    .unwrap();
                fixture
                    .store
                    .complete_supervisor_response(
                        &other.job.id,
                        "other-supervisor",
                        &dm::SupervisorResponseProposal {
                            classification: None,
                            verification: None,
                            acknowledgement: other.digest,
                            interpretation:
                                "Unavailable external environment; do not retry unchanged".into(),
                            action: dm::SupervisorResponseAction::KeepBlocked,
                            patch: None,
                            configuration: None,
                            deferred_verifications: vec![],
                            clarification: None,
                        },
                    )
                    .unwrap();
            }
            fixture.propose_replan();
            fixture.approve();
            assert_eq!(
                fixture
                    .store
                    .decision(&fixture.response.job.decision_id)
                    .unwrap()
                    .status,
                "awaiting_supervisor"
            );
            fixture.store.verify().unwrap();
            let plan = fixture.store.plan(&fixture.plan.id).unwrap();
            let context = fixture
                .store
                .context(
                    &plan,
                    "A",
                    "scoped-resume",
                    "fix",
                    &dm::policy(fixture.root.path()).unwrap(),
                )
                .unwrap();
            assert_eq!(
                context.plan_reconciliations[0]["decision_id"],
                fixture.response.job.decision_id
            );
            let rendered = context.render();
            assert!(rendered.contains("continue the authorized revised task contract"));
            assert!(rendered.contains("Native per-plan reconciliation receipts"));
            assert!(rendered.contains("\"status\": \"awaiting_supervisor\""));
            assert!(dm::pending_for_task(fixture.root.path(), "A")
                .unwrap()
                .is_none());
            assert_applied_retained_fix_resumes(fixture);
        }
    }
}
