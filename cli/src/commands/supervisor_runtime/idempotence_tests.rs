//! Idempotence harness for supervisor interventions: repeating an intervention
//! on unchanged evidence must have bounded effects (attempts, wakeups and
//! archived bytes), and new evidence must re-arm it.
use super::{policy, workspace};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn git(root: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A retained supervisor worktree with generated logs that `archive` copies.
fn worktree() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(root.join("docs/verification")).unwrap();
    std::fs::write(root.join("docs/verification/run.log"), "x".repeat(4096)).unwrap();
    std::fs::write(root.join("source.rs"), "fn main() {}\n").unwrap();
    git(root, &["add", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e.invalid",
            "commit",
            "-qm",
            "base",
        ],
    );
    temp
}

fn report(status: &str) -> super::report::Intervention {
    serde_json::from_value(json!({"incident":{"id":"incident","run_id":"run","epoch":1,"reason":"handoff","tasks":[],"recent_events":[]},"attempt":1,"status":status,"tool":null,"diagnosis":null,"worktree":null,"validation":[],"commit":null,"restart_pid":null,"detail":"MACC-CHECKPOINT-CONTEXT-DRIFT: decision-only refresh refused"})).unwrap()
}

struct Observed {
    attempts: u32,
    copies: usize,
    references: usize,
}

/// Drive the monitor's ledger transitions (`ready` → attempt → archive →
/// `settle`) for `rounds` watchdog cycles, each far past any backoff.
fn drive(
    pending: &mut policy::Pending,
    context: &Value,
    status: &str,
    source: &Path,
    logs: &Path,
    rounds: u32,
    max_attempts: u32,
    now: &mut i64,
) -> Observed {
    let mut observed = Observed {
        attempts: 0,
        copies: 0,
        references: 0,
    };
    for _ in 0..rounds {
        *now += 10 * 3600;
        if !policy::ready(pending, context.clone(), *now, max_attempts) {
            continue;
        }
        pending.attempts += 1;
        pending.sequence += 1;
        observed.attempts += 1;
        let dir: PathBuf = logs.join(format!("incident-attempt-{}", pending.sequence));
        workspace::archive(source, &dir).unwrap();
        if dir.join("evidence").is_dir() {
            observed.copies += 1;
        }
        if dir.join("evidence-reference.json").is_file() {
            observed.references += 1;
        }
        let report = report(status);
        policy::settle(pending, &report, None, *now, 30);
        if policy::pending_exhausted(pending, &report.status, max_attempts) {
            pending.next_check = None;
        }
    }
    observed
}

#[test]
fn unchanged_pending_handoff_has_bounded_attempts_and_archives_once() {
    let source = worktree();
    let logs = tempfile::tempdir().unwrap();
    let context = json!({"head":"a","checkpoint_revision":["c1"]});
    let mut pending = policy::Pending::default();
    let mut now = 0;
    for status in ["resume_pending", "integration_deferred"] {
        let logs = logs.path().join(status);
        let mut pending = policy::Pending::default();
        let observed = drive(
            &mut pending,
            &context,
            status,
            source.path(),
            &logs,
            50,
            3,
            &mut now,
        );
        assert_eq!(observed.attempts, 3, "{status}");
        assert_eq!(
            observed.copies, 1,
            "{status}: unchanged evidence is copied once"
        );
        assert_eq!(observed.references, 2, "{status}");
        assert_eq!(pending.next_check, None, "{status}: no wakeup is scheduled");
        let action = policy::next_action(&pending, &report(status), 3).unwrap();
        assert!(action.contains("Automatic retries stopped"), "{action}");
    }
    // New evidence re-arms the handoff with a fresh budget, and changed
    // worktree content is archived again.
    let logs = logs.path().join("rearmed");
    drive(
        &mut pending,
        &context,
        "resume_pending",
        source.path(),
        &logs,
        10,
        3,
        &mut now,
    );
    std::fs::write(source.path().join("docs/verification/run.log"), "changed").unwrap();
    let changed = json!({"head":"b","checkpoint_revision":["c2"]});
    let observed = drive(
        &mut pending,
        &changed,
        "resume_pending",
        source.path(),
        &logs,
        10,
        3,
        &mut now,
    );
    assert_eq!(observed.attempts, 3);
    assert_eq!(observed.copies, 1);
}

#[test]
fn pending_rechecks_back_off_exponentially_up_to_an_hour() {
    assert_eq!(policy::pending_backoff(30, 1), 60);
    assert_eq!(policy::pending_backoff(30, 2), 120);
    assert_eq!(policy::pending_backoff(30, 3), 240);
    assert_eq!(policy::pending_backoff(30, 40), 3600);
    assert_eq!(policy::pending_backoff(7200, 1), 7200);
    let mut pending = policy::Pending {
        attempts: 2,
        ..Default::default()
    };
    policy::settle(&mut pending, &report("resume_pending"), None, 1000, 30);
    assert_eq!(pending.next_check, Some(1120));
}

#[test]
fn an_approval_wait_keeps_rechecking_without_an_attempt_cap() {
    let source = worktree();
    let logs = tempfile::tempdir().unwrap();
    let context = json!({"head":"a"});
    let mut pending = policy::Pending::default();
    let mut now = 0;
    let observed = drive(
        &mut pending,
        &context,
        "awaiting_approval",
        source.path(),
        logs.path(),
        8,
        3,
        &mut now,
    );
    assert_eq!(observed.attempts, 8);
    assert_eq!(observed.copies, 1);
    assert!(pending.next_check.is_some());
}
