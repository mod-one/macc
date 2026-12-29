use super::*;

// No individual Git operation stalls for a full window. Together the two
// operations cross the old fixed readiness deadline in the same startup.
#[test]
fn progressing_handoff_can_cross_the_pre_ready_window() {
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
    sleep 16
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
    retry_with(root, &db, cmd);
    let receipt = |step: &str| fs::read_to_string(bin.join(step).join("receipt")).unwrap();
    assert_eq!(receipt("merge"), receipt("checkout"));
}
