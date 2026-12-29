//! Stop a coordinator run that keeps recording the same failure.
//!
//! Every refresh path is expected to avoid retrying an unchanged failure, but a
//! new path can regress. This breaker is the generic backstop: when one task
//! receives the same blocking/error event (type, status and message with its
//! volatile parts removed) more than [`THRESHOLD`] times within [`WINDOW_SECS`],
//! the run stops with an explicit error instead of spinning. The failed run is
//! an incident the supervisor picks up.
use crate::coordinator::CoordinatorEventRecord;
use std::collections::{HashMap, VecDeque};

/// Identical events tolerated within the window before the run stops.
pub const THRESHOLD: usize = 8;
/// Sliding window, in seconds.
pub const WINDOW_SECS: i64 = 300;

/// Message with hashes, ref names and numbers replaced by placeholders, so
/// the same failure reported with a new backup ref or timestamp compares equal.
pub fn normalize(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut token = String::new();
    let flush = |token: &mut String, out: &mut String| {
        if token.is_empty() {
            return;
        }
        let hex = token.len() >= 7 && token.chars().all(|c| c.is_ascii_hexdigit());
        if hex {
            out.push('#');
        } else {
            // Digit runs inside a token (timestamps such as `07T20`) collapse too.
            let mut digits = false;
            for c in token.chars() {
                if c.is_ascii_digit() {
                    if !digits {
                        out.push('0');
                    }
                    digits = true;
                } else {
                    out.push(c);
                    digits = false;
                }
            }
        }
        token.clear();
    };
    for c in message.chars() {
        if c.is_ascii_alphanumeric() {
            token.push(c);
        } else {
            flush(&mut token, &mut out);
            out.push(c);
        }
    }
    flush(&mut token, &mut out);
    out
}

/// A repeated event that stopped the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trip {
    pub task_id: String,
    pub event_type: String,
    pub count: usize,
    pub message: String,
}

impl Trip {
    pub fn reason(&self) -> String {
        format!(
            "Coordinator loop breaker: task {} recorded the same {} event {} times within {} minutes ({}). The run stopped instead of retrying an unchanged failure; inspect the task's recorded cause with `macc coordinator status`, fix it, then restart the coordinator.",
            self.task_id,
            self.event_type,
            self.count,
            WINDOW_SECS / 60,
            self.message.lines().next().unwrap_or_default()
        )
    }
}

#[derive(Debug, Default)]
pub struct LoopBreaker {
    cursor: Option<i64>,
    seen: HashMap<String, VecDeque<i64>>,
}

impl LoopBreaker {
    /// Start counting after the ingestion cursor: events of earlier runs never trip this one.
    pub fn start_after(&mut self, cursor: i64) {
        self.cursor.get_or_insert(cursor);
    }

    pub fn cursor(&self) -> Option<i64> {
        self.cursor
    }

    /// Feed events newer than the cursor; `now` is in unix seconds.
    pub fn observe(&mut self, events: &[CoordinatorEventRecord], now: i64) -> Option<Trip> {
        let mut trip = None;
        for event in events {
            if let Some(cursor) = event.ingest_cursor {
                if self.cursor.is_some_and(|seen| seen >= cursor) {
                    continue;
                }
                self.cursor = Some(cursor);
            }
            let task = event.task_id.as_deref().unwrap_or_default();
            if task.is_empty() || task == "-" {
                continue;
            }
            if !matches!(event.severity(), Some("blocking" | "error")) {
                continue;
            }
            let message = event.message().unwrap_or_default();
            let key = format!(
                "{}\u{1f}{task}\u{1f}{}\u{1f}{}",
                event.event_type,
                event.status,
                normalize(message)
            );
            let at = chrono::DateTime::parse_from_rfc3339(&event.ts)
                .map(|t| t.timestamp())
                .unwrap_or(now);
            let times = self.seen.entry(key).or_default();
            times.push_back(at);
            while times.front().is_some_and(|t| *t < now - WINDOW_SECS) {
                times.pop_front();
            }
            if times.len() > THRESHOLD && trip.is_none() {
                trip = Some(Trip {
                    task_id: task.into(),
                    event_type: event.event_type.clone(),
                    count: times.len(),
                    message: message.into(),
                });
            }
        }
        trip
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(seq: i64, ts: &str, message: &str) -> CoordinatorEventRecord {
        let mut record: CoordinatorEventRecord = serde_json::from_value(serde_json::json!({
            "event_id": format!("e{seq}"), "seq": seq, "ts": ts, "task_id": "T",
            "type": "task_blocked", "status": "E901", "severity": "blocking",
            "payload": {"message": message}
        }))
        .unwrap();
        record.ingest_cursor = Some(seq);
        record
    }

    #[test]
    fn volatile_parts_do_not_hide_a_repeated_failure() {
        let a = "Repair conflicts; original work at refs/macc/recovery/e85f8c8ffe42c6de9a2bea64f39deb4b7d2a8cbf-95cd981bee46797e5f7574d7903e110e0151fa8f at 2026-12-07T20:13:01Z";
        let b = "Repair conflicts; original work at refs/macc/recovery/156acf1517754ceecd943781e6a70910d7335d91-72dcf80696d2218fbf0272d863144f028580b33d at 2026-12-07T20:13:04Z";
        assert_eq!(normalize(a), normalize(b));
        assert_ne!(
            normalize("conflict in auth.ts"),
            normalize("conflict in form.ts")
        );
    }

    #[test]
    fn a_failure_repeated_every_few_seconds_trips_the_breaker() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-07T20:14:00Z")
            .unwrap()
            .timestamp();
        let mut breaker = LoopBreaker::default();
        breaker.start_after(0);
        let events: Vec<_> = (0..THRESHOLD as i64 + 1)
            .map(|i| {
                event(
                    i + 1,
                    &format!("2026-12-07T20:13:{:02}Z", i * 3),
                    &format!("Repair conflicts at refs/macc/recovery/{:040x}", i + 1),
                )
            })
            .collect();
        assert!(breaker.observe(&events[..THRESHOLD], now).is_none());
        let trip = breaker.observe(&events[THRESHOLD..], now).expect("trip");
        assert_eq!(trip.task_id, "T");
        assert_eq!(trip.count, THRESHOLD + 1);
        assert!(trip.reason().contains("loop breaker"));
        assert_eq!(breaker.cursor(), Some(THRESHOLD as i64 + 1));
    }

    #[test]
    fn spaced_or_distinct_failures_do_not_trip() {
        let mut breaker = LoopBreaker::default();
        let base = chrono::DateTime::parse_from_rfc3339("2026-12-07T20:00:00Z")
            .unwrap()
            .timestamp();
        // Same failure, but one every 10 minutes.
        for i in 0..20i64 {
            let ts = chrono::DateTime::from_timestamp(base + i * 600, 0)
                .unwrap()
                .to_rfc3339();
            assert!(breaker
                .observe(&[event(i, &ts, "Repair conflicts")], base + i * 600)
                .is_none());
        }
        // Many failures, each different.
        let ts = chrono::DateTime::from_timestamp(base, 0)
            .unwrap()
            .to_rfc3339();
        let distinct: Vec<_> = (0..20)
            .map(|i| {
                event(
                    100 + i,
                    &ts,
                    &format!(
                        "conflict in file-{}.ts",
                        [
                            "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n",
                            "o", "p", "q", "r", "s", "t"
                        ][i as usize]
                    ),
                )
            })
            .collect();
        assert!(breaker.observe(&distinct, base).is_none());
    }
}
