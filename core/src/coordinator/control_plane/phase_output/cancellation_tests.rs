use super::phase_output;
use std::{
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

#[test]
fn cancellation_allows_runner_cleanup_and_retains_its_final_output() {
    let root = tempfile::tempdir().unwrap();
    let ready = root.path().join("ready");
    let receipt = root.path().join("released");
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let marker = ready.clone();
    let released = receipt.clone();
    let worker = std::thread::spawn(move || {
        let mut command = Command::new("sh");
        command.arg("-c").arg("trap 'printf released > \"$2\"; printf \"cleanup evidence\\n\"; exit 143' TERM; touch \"$1\"; sleep 30 & wait").arg("fixture").arg(marker).arg(released);
        phase_output(&Default::default(), &mut command, Some(&flag), || {}).unwrap()
    });
    for _ in 0..100 {
        if ready.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ready.exists());
    cancelled.store(true, Ordering::Release);
    let output = worker.join().unwrap().output;
    assert!(!output.status.success());
    assert_eq!(std::fs::read_to_string(receipt).unwrap(), "released");
    assert!(String::from_utf8_lossy(&output.stdout).contains("cleanup evidence"));
}

#[test]
fn phase_process_cancellation_reaps_child_and_descendants() {
    let root = tempfile::tempdir().unwrap();
    let pids = root.path().join("pids");
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel = cancelled.clone();
    let pid_file = pids.clone();
    let worker = std::thread::spawn(move || {
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("sleep 30 & printf '%s %s' \"$$\" \"$!\" > \"$1\"; wait")
            .arg("phase-test")
            .arg(pid_file);
        phase_output(&Default::default(), &mut command, Some(&cancel), || {}).unwrap()
    });
    for _ in 0..100 {
        if pids.exists()
            && !std::fs::read_to_string(&pids)
                .unwrap_or_default()
                .is_empty()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let pids = std::fs::read_to_string(pids).unwrap();
    cancelled.store(true, Ordering::Release);
    let output = worker.join().unwrap().output;
    assert!(!output.status.success());
    let parent: i32 = pids.split_whitespace().next().unwrap().parse().unwrap();
    assert_eq!(unsafe { libc::kill(parent, 0) }, -1, "child must be reaped");
    let child: i32 = pids.split_whitespace().nth(1).unwrap().parse().unwrap();
    // A descendant can briefly remain a zombie until the system reaps it;
    // neither a live sleeper nor an output pipe may outlive cancellation.
    let stopped = || {
        let stat = std::fs::read_to_string(format!("/proc/{child}/stat")).unwrap_or_default();
        stat.is_empty() || stat.split_whitespace().nth(2) == Some("Z")
    };
    for _ in 0..100 {
        if stopped() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        stopped(),
        "descendant must have received group cancellation"
    );
}

#[cfg(target_os = "linux")]
fn inherited_writer(launch: &str, cancel: bool, expect_closed: bool) {
    use std::{path::Path, sync::mpsc, time::Instant};

    let root = tempfile::tempdir().unwrap();
    let dir = root.path().to_owned();
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let (done, rx) = mpsc::channel();
    // The marker is written by the writer itself, after setsid or exec.
    // Dropping the directory releases a surviving writer even on test failure.
    let mut command = Command::new("bash");
    command
        .arg("-c")
        .arg(format!(
            r#"
        printf '%s' "$$" > "$1/parent"
        {launch} sh -c '
            printf diagnostic
            printf warning >&2
            printf "%s" "$$" > "$1/writer"
            while [ -d "$1" ] && [ ! -f "$1/release" ]; do sleep 0.05; done
            printf released > "$1/finished"
        ' writer "$1" &
        exit 0
    "#
        ))
        .arg("phase-test")
        .arg(&dir);
    let worker = std::thread::spawn(move || {
        let mut beats = 0;
        let result = phase_output(&Default::default(), &mut command, Some(&flag), || {
            beats += 1
        });
        let _ = done.send((result, beats));
    });
    let started = Instant::now();
    loop {
        let parent = std::fs::read_to_string(dir.join("parent")).unwrap_or_default();
        if !parent.is_empty()
            && !Path::new("/proc").join(parent).exists()
            && std::fs::read_to_string(dir.join("writer")).is_ok_and(|s| !s.is_empty())
        {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "launcher must be reaped before cancellation"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    let timeout = if cancel {
        cancelled.store(true, Ordering::Release);
        Duration::from_secs(1)
    } else {
        super::EXIT_DRAIN + Duration::from_secs(1)
    };
    let (result, beats) = rx
        .recv_timeout(timeout)
        .expect("inherited writer must not hold the phase open");
    worker.join().unwrap();
    let captured = result.unwrap();
    assert_eq!(beats, 1, "no heartbeat after launcher exit");
    assert!(captured.output.status.success());
    assert_eq!(captured.output.stdout, b"diagnostic");
    assert_eq!(captured.output.stderr, b"warning");
    assert_eq!(captured.incomplete, !expect_closed);
    if !expect_closed {
        std::fs::write(dir.join("release"), "").unwrap();
        let released = Instant::now();
        while !dir.join("finished").exists() {
            assert!(
                released.elapsed() < Duration::from_secs(2),
                "unverified or detached writer was killed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn cancellation_also_interrupts_pipe_drain_after_the_runner_exits() {
    inherited_writer("", true, true);
}

#[cfg(target_os = "linux")]
#[test]
fn cancellation_preserves_partial_output_without_waiting_for_a_detached_writer() {
    inherited_writer("setsid", true, false);
}

#[cfg(target_os = "linux")]
#[test]
fn cancellation_spares_same_group_writer_without_matching_generation() {
    inherited_writer("env -u MACC_PERFORMER_GENERATION", true, false);
}

#[cfg(target_os = "linux")]
#[test]
fn detached_writer_cannot_hold_normal_exit_open() {
    inherited_writer("setsid", false, false);
}

#[test]
fn phase_output_drains_large_stdout_and_stderr_without_deadlock() {
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg("head -c 131072 /dev/zero; head -c 131072 /dev/zero >&2; exit 7");
    let output = phase_output(&Default::default(), &mut command, None, || {})
        .unwrap()
        .output;
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stdout.len(), 131072);
    assert_eq!(output.stderr.len(), 131072);
}
