//! Heartbeat identity and monotonic phase-local time for live and replayed observations.
use super::TaskRuntime;
use chrono::{DateTime, Utc};

impl TaskRuntime {
    /// Explicit runtime mutations use the same phase clock in JSON and SQLite.
    pub(crate) fn update_phase_clock(
        &mut self,
        phase: &str,
        status: &str,
        attempt: Option<i64>,
        now: &str,
        pulse: &str,
    ) {
        let changed = (!phase.is_empty() && self.current_phase.as_deref() != Some(phase))
            || (attempt.is_some() && self.attempt != attempt);
        let starting = status == "running"
            && (changed
                || self.status.as_deref() != Some("running")
                || self.phase_started_at.as_deref().is_none_or(str::is_empty));
        self.status = Some(status.into());
        if !phase.is_empty() {
            self.current_phase = Some(phase.into());
        }
        if attempt.is_some() {
            self.attempt = attempt;
        }
        if changed || starting {
            self.heartbeat_source = None;
            self.last_heartbeat = None;
        }
        if starting {
            if self.started_at.as_deref().is_none_or(str::is_empty) {
                self.start_attempt(now);
            }
            self.phase_started_at = Some(now.into());
        }
        if let Ok(time) = pulse.parse() {
            self.observe_heartbeat(time);
        }
        if matches!(status, "idle" | "phase_done" | "failed" | "stale") {
            self.phase_started_at = None;
        }
    }

    fn heartbeat_start(&self) -> Option<DateTime<Utc>> {
        self.phase_started_at
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(self.started_at.as_deref())?
            .parse()
            .ok()
    }

    /// Older registries may still carry the previous phase's saved pulse.
    pub(crate) fn discard_previous_pulse(&mut self) {
        if let Some(saved) = &self.last_heartbeat {
            if saved
                .parse::<DateTime<Utc>>()
                .ok()
                .is_none_or(|t| Some(t) < self.heartbeat_start())
            {
                self.last_heartbeat = None;
            }
        }
    }

    /// Inner runner attempts restart at one on every launch. The coordinator's
    /// task attempt counter is independent of this runner-local numbering.
    pub(crate) fn heartbeat_rank(&self, key: &str, started_ms: i64) -> Option<i64> {
        let (source, number) = key.rsplit_once(':').unwrap_or(("", key));
        if let Some(expected) = &self.heartbeat_source {
            return if source == expected {
                number.parse().ok()
            } else {
                None
            };
        }
        // Older registries and explicit runtime transitions have no launch
        // source. Match the attempt if present, otherwise use the first pulse
        // of each source, never its latest arrival, to order the attempts.
        if self
            .heartbeat_start()
            .is_some_and(|start| started_ms < start.timestamp_millis())
        {
            return None;
        }
        if let Some(attempt) = self.attempt {
            if number.parse::<i64>().ok() != Some(attempt) {
                return None;
            }
        }
        Some(started_ms)
    }

    pub(crate) fn observe_heartbeat(&mut self, time: DateTime<Utc>) -> bool {
        if self.heartbeat_start().is_some_and(|start| time < start)
            || self
                .last_heartbeat
                .as_deref()
                .and_then(|s| s.parse::<DateTime<Utc>>().ok())
                .is_some_and(|last| time <= last)
        {
            return false;
        }
        self.last_heartbeat = Some(time.to_rfc3339());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_phase_and_attempt_changes_reset_the_clock_but_pulses_cannot_rewind_it() {
        let mut rt = TaskRuntime::default();
        let dev = "2026-12-29T10:00:00Z";
        let fix = "2026-12-29T10:00:10Z";
        let retry = "2026-12-29T10:00:20Z";
        rt.update_phase_clock("dev", "running", Some(1), dev, dev);
        assert!(rt.last_heartbeat.is_some());
        rt.update_phase_clock("fix", "running", Some(1), fix, dev);
        assert_eq!(rt.last_heartbeat, None);
        rt.update_phase_clock("fix", "running", Some(1), fix, fix);
        assert!(rt.last_heartbeat.is_some());
        rt.update_phase_clock("fix", "running", Some(2), retry, fix);
        assert_eq!(rt.phase_started_at.as_deref(), Some(retry));
        assert_eq!(rt.last_heartbeat, None);
        rt.update_phase_clock("fix", "running", Some(2), retry, "2026-12-29T10:00:21Z");
        rt.update_phase_clock("fix", "running", Some(2), retry, retry);
        assert_eq!(
            rt.last_heartbeat.as_deref(),
            Some("2026-12-29T10:00:21+00:00")
        );
    }
}
