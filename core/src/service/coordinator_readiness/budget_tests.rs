use super::*;
use tick_progress::recovery::Step;
#[test]
fn only_new_recovery_milestones_extend_observation_and_extensions_are_bounded() {
    use tick_progress::recovery::{Milestone, STARTUP};
    let run = run();
    let mut tick = tick_progress::TickProgress {
        run_id: run.run_id.clone(),
        pid: run.pid as u32,
        epoch: run.epoch,
        stage: STARTUP.into(),
        since_ms: 0,
        process_identity: Some("initial".into()),
        activity: None,
        recovery: Default::default(),
    };
    let mut progress = RecoveryProgress::new(Duration::from_secs(300), Duration::ZERO);
    let mut observe =
        |tick: &mut tick_progress::TickProgress, task: &str, step, when: i64, now: i64| {
            tick.recovery.insert(
                task.into(),
                Milestone {
                    step,
                    at_ms: when * 1000,
                },
            );
            progress.observe(
                Duration::from_secs(now as u64),
                now * 1000,
                &run,
                tick,
                Some(&["A".into()]),
            );
            progress.deadline.as_secs()
        };
    tick.epoch -= 1;
    assert_eq!(observe(&mut tick, "A", Step::Finalized, 100, 100), 300);
    tick.epoch += 1;
    tick.recovery.clear();
    assert_eq!(observe(&mut tick, "B", Step::Finalized, 150, 150), 300);
    assert_eq!(
        observe(&mut tick, "A", Step::RetainedSnapshot, 210, 250),
        510
    );
    assert_eq!(
        observe(&mut tick, "A", Step::RetainedSnapshot, 310, 310),
        510
    );
    tick.process_identity = Some("reused-pid".into());
    assert_eq!(observe(&mut tick, "A", Step::Finalized, 400, 400), 510);
    tick.process_identity = Some("initial".into());
    assert_eq!(observe(&mut tick, "A", Step::MergeValidated, 450, 480), 750);
    assert_eq!(observe(&mut tick, "A", Step::SnapshotPinned, 550, 550), 750);
    assert_eq!(
        observe(&mut tick, "A", Step::CheckoutPublished, 700, 700),
        1000
    );
    assert_eq!(
        observe(&mut tick, "A", Step::CheckpointPublished, 950, 950),
        1200
    );
    assert_eq!(
        observe(&mut tick, "A", Step::RegistryPublished, 1150, 1150),
        1200
    );
}

#[test]
fn readiness_cannot_restart_a_frozen_budget_or_replay_another_run() {
    use tick_progress::recovery::{Milestone, STARTUP, SYNC};
    let mut run = run();
    let mut tick = tick_progress::TickProgress {
        run_id: run.run_id.clone(),
        pid: run.pid as u32,
        epoch: run.epoch,
        stage: STARTUP.into(),
        since_ms: 0,
        process_identity: Some("child".into()),
        activity: None,
        recovery: Default::default(),
    };
    let mut progress = RecoveryProgress::new(Duration::from_secs(30), Duration::from_secs(30));
    let mut sample =
        |run: &CoordinatorRun, tick: &mut tick_progress::TickProgress, step, now: i64| {
            tick.recovery.insert(
                "A".into(),
                Milestone {
                    step,
                    at_ms: now * 1000,
                },
            );
            progress.observe(
                Duration::from_secs(now as u64),
                now * 1000,
                run,
                tick,
                Some(&["A".into()]),
            );
            progress.deadline.as_secs()
        };
    assert_eq!(sample(&run, &mut tick, Step::SnapshotPinned, 3), 33);
    assert_eq!(sample(&run, &mut tick, Step::CheckoutAuthorized, 20), 50);
    tick.stage = SYNC.into();
    assert_eq!(sample(&run, &mut tick, Step::CheckoutAuthorized, 41), 50);
    // Even a matching tick/run pair must belong to the original launch.
    run.epoch += 1;
    tick.epoch = run.epoch;
    assert_eq!(sample(&run, &mut tick, Step::Finalized, 43), 50);
    run.epoch -= 1;
    tick.epoch = run.epoch;
    run.run_id = "another".into();
    tick.run_id.clone_from(&run.run_id);
    assert_eq!(sample(&run, &mut tick, Step::Finalized, 44), 50);
    run.run_id = "new".into();
    tick.run_id.clone_from(&run.run_id);
    assert_eq!(sample(&run, &mut tick, Step::CheckoutWritten, 51), 50);
}

fn run() -> CoordinatorRun {
    CoordinatorRun {
        run_id: "new".into(),
        pid: 123,
        hostname: "test".into(),
        started_at: "2026-01-01T10:00:00Z".into(),
        last_tick_at: None,
        stopped_at: None,
        status: "running".into(),
        epoch: 2,
        version: "test".into(),
        stop_reason: None,
    }
}
