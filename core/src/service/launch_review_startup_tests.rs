//! Exercise the reviewed launch path after its initial window has elapsed.
use super::*;
use crate::{
    coordinator::managed_command_registry::{ManagedCommandRecord, ManagedCommandRegistry},
    coordinator_storage::{CoordinatorRun, CoordinatorStoragePaths, SqliteStorage},
    process_ownership::launched_group::{LaunchedGroup, Scope},
};
use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq)]
enum Startup {
    Progressing,
    Frozen,
    UnrelatedChild,
    ReplacedLauncher,
}

#[test]
fn reviewed_launch_credits_checkout_before_ready() {
    check(Startup::Progressing);
}

#[test]
fn reviewed_launch_stops_frozen_session() {
    check(Startup::Frozen);
}

#[test]
fn reviewed_launch_rejects_an_unrelated_live_child() {
    check(Startup::UnrelatedChild);
}

#[test]
fn reviewed_launch_leaves_a_replacement_generation_alone() {
    check(Startup::ReplacedLauncher);
}

fn check(case: Startup) {
    let (_root, paths, engine) = fixture("main");
    let request = decision(&engine.coordinator_launch_review(&paths).unwrap());
    let generation = uuid::Uuid::new_v4();
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "sleep 10 & echo $!; read line; kill $!; wait"])
        .env(Scope::CoordinatorSession.env(), generation.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    // SAFETY: setsid is async-signal-safe and acts only on this child.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut shell = cmd.spawn().unwrap();
    let leader = shell.id() as i32;
    let child: u32 = BufReader::new(shell.stdout.take().unwrap())
        .lines()
        .next()
        .unwrap()
        .unwrap()
        .parse()
        .unwrap();
    let pid = if case == Startup::UnrelatedChild {
        std::process::id()
    } else {
        child
    };
    let project = paths.clone();
    engine.real_rollback.set(true);
    engine.launch.replace(Some(Box::new(move || {
        let group = LaunchedGroup::from_child(leader, generation, Scope::CoordinatorSession);
        let mut record = ManagedCommandRecord::new(&project, "run", leader);
        record.group = Some(group.clone());
        if case == Startup::ReplacedLauncher {
            record.group.as_mut().unwrap().generation = uuid::Uuid::new_v4();
        }
        ManagedCommandRegistry::new(&project.root)
            .upsert(record)
            .unwrap();
        let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&project));
        db.upsert_coordinator_run(&CoordinatorRun {
            run_id: "new".into(),
            pid: pid.into(),
            hostname: "test".into(),
            started_at: chrono::Utc::now().to_rfc3339(),
            last_tick_at: None,
            stopped_at: None,
            status: "running".into(),
            epoch: 2,
            version: "test".into(),
            stop_reason: None,
        })
        .unwrap();
        let state = project.macc_dir.join("state");
        let results = state.join("managed-command-results");
        fs::create_dir_all(&results).unwrap();
        fs::write(
            results.join(format!("run-{leader}.generation")),
            generation.to_string(),
        )
        .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let recent = matches!(case, Startup::Progressing | Startup::UnrelatedChild);
        let at_ms = now - if recent { 10000 } else { 31000 };
        let tick = serde_json::json!({
            "pid":pid,"process_identity":crate::process_ownership::process_identity(pid.into()),
            "stage":"startup recovery","run_id":"new","epoch":2,"since_ms":now-31000,
            "recovery":{"A":{"step":"checkout_authorized","at_ms":at_ms}}
        });
        fs::write(state.join("coordinator-tick.json"), tick.to_string()).unwrap();
        let ready = results.join(format!("run-{leader}.ready"));
        if case == Startup::Progressing {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                fs::write(ready, pid.to_string()).unwrap();
            });
        } else if case == Startup::UnrelatedChild {
            fs::write(ready, pid.to_string()).unwrap();
        }
        ManagedLaunch {
            group,
            started: Instant::now() - Duration::from_secs(31),
            preparation_timeout: Duration::ZERO,
        }
    })));
    let result = engine.coordinator_launch_confirmed(&paths, &request, None);
    // Closing stdin lets surviving shells clean up their own child.
    let status = shell.wait().unwrap();
    if case == Startup::Progressing {
        result.unwrap();
        assert!(status.success());
        assert_eq!(engine.supervisors.get(), 1);
        assert_eq!(engine.stops.get(), 0);
    } else {
        let message = result.unwrap_err().to_string();
        assert!(message.contains("readiness timed out"), "{message}");
        assert_eq!(engine.supervisors.get(), 0);
        assert_eq!(engine.stops.get(), 1);
        if case == Startup::ReplacedLauncher {
            assert!(message.contains("no signal sent"), "{message}");
            assert!(status.success());
        } else {
            assert!(message.contains("rollback: stopped"), "{message}");
            assert!(!status.success());
        }
    }
}
