//! Native readiness probes have a separate clock from AI repair attempts.
use macc_core::{
    config::CoordinatorConfig,
    coordinator::resume_check::{self, Category},
    coordinator_storage::{CoordinatorReader, CoordinatorRun},
    ProjectPaths, Result,
};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Schedule {
    owner: Option<(String, i64, String)>,
    due: Option<Instant>,
    delay: u64,
}

impl Schedule {
    fn changed(&self, run: &CoordinatorRun) -> bool {
        self.owner.as_ref().is_none_or(|(id, epoch, status)| {
            *id != run.run_id || *epoch != run.epoch || *status != run.status
        })
    }
    fn due(&mut self, run: &CoordinatorRun, signal: bool, now: Instant) -> bool {
        if signal || self.changed(run) {
            self.owner = Some((run.run_id.clone(), run.epoch, run.status.clone()));
            self.delay = 0;
        } else if self.due.is_some_and(|at| now < at) {
            return false;
        }
        self.delay = (self.delay * 2).clamp(5, 300);
        self.due = Some(now + Duration::from_secs(self.delay));
        true
    }

    pub(super) fn poll(
        &mut self,
        paths: &ProjectPaths,
        config: Option<&CoordinatorConfig>,
        run: Option<&CoordinatorRun>,
        running: bool,
        response: bool,
    ) -> Result<bool> {
        let Some(run) = run else { return Ok(false) };
        // A drain or explicit stop must never be undone by an observation.
        if !(running && run.status == "running"
            || matches!(run.status.as_str(), "blocked" | "failed" | "crashed"))
        {
            return Ok(false);
        }
        let initial = self.changed(run);
        let requested = response || (!running && resume_check::replay_requested(&paths.root));
        if !self.due(run, requested, Instant::now()) {
            return Ok(false);
        }
        if !requested && !initial {
            let registry =
                CoordinatorReader::configured(paths, config, &Default::default())?.registry()?;
            if !registry.tasks.iter().any(|t| {
                t.state == "blocked"
                    && t.task_runtime
                        .resume_checks
                        .iter()
                        .any(|r| r.category == Category::TechnicalCondition)
            }) && !macc_core::prd_queue::has_parked_checks(&paths.root, config)?
            {
                // Check cheaply for new registrations, without replaying human waits.
                self.delay = 0;
                self.due = Some(Instant::now() + Duration::from_secs(30));
                // A diagnosis can have released the last task just after a tick.
                return Ok(!running);
            }
        }
        if running {
            resume_check::request_replay(paths)?;
            return Ok(false);
        }
        resume_check::replay_after_responses(&paths.root, config)?;
        Ok(true)
    }
}

#[test]
fn periodic_probe_backoff_is_bounded_and_answers_or_a_new_run_are_immediate() {
    let mut schedule = Schedule::default();
    let mut now = Instant::now();
    let mut run = CoordinatorRun {
        run_id: "run".into(),
        epoch: 1,
        status: "blocked".into(),
        pid: 0,
        hostname: String::new(),
        started_at: String::new(),
        last_tick_at: None,
        stopped_at: None,
        version: String::new(),
        stop_reason: None,
    };
    for delay in [5, 10, 20, 40, 80, 160, 300, 300] {
        assert!(schedule.due(&run, false, now));
        assert_eq!(schedule.delay, delay);
        now += Duration::from_secs(delay);
        assert!(!schedule.due(&run, false, now - Duration::from_millis(1)));
    }
    assert!(schedule.due(&run, true, now - Duration::from_secs(1)));
    assert_eq!(schedule.delay, 5);
    run.epoch += 1;
    assert!(schedule.due(&run, false, now));
    assert_eq!(schedule.delay, 5);
}
