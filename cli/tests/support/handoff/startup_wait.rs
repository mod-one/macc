use super::*;

// No individual Git operation stalls for a full window. Together the two
// operations cross the old fixed readiness deadline in the same startup.
#[test]
fn progressing_handoff_can_cross_the_pre_ready_window() {
    delayed_startup(true, false);
}

#[test]
fn ordinary_start_keeps_progressing_checkout_alive() {
    delayed_startup(false, false);
}

#[test]
fn ordinary_start_rolls_back_a_frozen_checkout_despite_an_unrelated_ready_pid() {
    delayed_startup(false, true);
}

fn delayed_startup(supervised: bool, freeze: bool) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let db = fixture::setup(root);
    let paths = macc_core::ProjectPaths::from_root(root);
    let mut config = macc_core::load_canonical_config(&paths.config_path).unwrap();
    config
        .automation
        .supervisor
        .as_mut()
        .unwrap()
        .log_analysis_window_seconds = 30;
    macc_core::save_canonical_config(&paths, &config).unwrap();
    git(
        root,
        &[
            "commit",
            "-qm",
            "Observe a 30 second window",
            "--",
            ".macc/macc.yaml",
        ],
    );

    let bin = paths.macc_dir.join("delay-bin");
    fs::create_dir_all(&bin).unwrap();
    fixture::executable(
        &bin.join("git"),
        r#"#!/bin/bash
set -eu
export PATH="$ORIGINAL_PATH"
case "$*" in
    "merge-tree --write-tree "*) step=merge ;;
    "read-tree -m -u "*) step=checkout ;;
    *) exec git "$@" ;;
esac
if [[ -n ${MACC_COORDINATOR_READY_FILE:-} && ! -e $MACC_COORDINATOR_READY_FILE ]] &&
   mkdir "$DELAY_DIR/$step" 2>/dev/null; then
    echo "$MACC_COORDINATOR_READY_FILE" > "$DELAY_DIR/$step/receipt"
    if [[ -n ${UNRELATED_PID:-} ]]; then
        echo "$UNRELATED_PID" > "$MACC_COORDINATOR_READY_FILE"
        sleep 60
    else
        sleep 16
    fi
fi
exec git "$@"
"#,
    );
    let path = std::env::var_os("PATH").unwrap();
    let mut cmd = command(root, MACC);
    cmd.env("ORIGINAL_PATH", &path).env("DELAY_DIR", &bin).env(
        "PATH",
        std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(&path)))
            .unwrap(),
    );
    if freeze {
        cmd.env("UNRELATED_PID", std::process::id().to_string());
    }
    if supervised {
        retry_with(root, &db, cmd);
    } else {
        let output = cmd
            .args(["coordinator", "run", "--no-client", "--no-supervisor"])
            .output()
            .unwrap();
        fs::write(root.join(".macc/finish"), "").unwrap();
        if freeze {
            let message = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{output:?}");
            assert!(
                message.contains("readiness timed out") && message.contains("rollback: stopped"),
                "{output:?}"
            );
            assert!(bin.join("merge/receipt").exists());
            assert!(!bin.join("checkout").exists());
            return;
        }
        assert!(output.status.success(), "{output:?}");
        acknowledged(root, &db);
        // Reopen storage as a delayed observer after the coordinator stopped.
        let reader = SqliteStorage::new(
            macc_core::coordinator_storage::CoordinatorStoragePaths::from_project_paths(&paths),
        );
        let dispatch = reader
            .load_recent_events(200)
            .unwrap()
            .into_iter()
            .rev()
            .find(|e| e.event_type == "task_dispatched" && e.task_id.as_deref() == Some("A"))
            .unwrap();
        let received = reader
            .load_events_after(dispatch.ingest_cursor.unwrap(), 200)
            .unwrap();
        let performer: Vec<_> = received
            .iter()
            .filter(|e| e.is_performer_runtime_event() && e.task_id.as_deref() == Some("A"))
            .collect();
        assert_eq!(
            performer
                .iter()
                .map(|e| e.event_type.as_str())
                .collect::<Vec<_>>(),
            ["started", "progress", "progress", "phase_result", "failed"]
        );
        assert_eq!(
            performer.iter().map(|e| e.seq).collect::<Vec<_>>(),
            [1, 2, 3, 4, 5]
        );
    }
    let receipt = |step: &str| fs::read_to_string(bin.join(step).join("receipt")).unwrap();
    assert_eq!(receipt("merge"), receipt("checkout"));
}
