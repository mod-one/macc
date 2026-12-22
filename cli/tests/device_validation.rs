#![cfg(unix)]
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn replay_binds_serial_apk_source_and_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".macc")).unwrap();
    fs::write(
        root.join(".gitignore"),
        "worktree.prd.json\n.macc/\n*.apk\nadb\n",
    )
    .unwrap();
    fs::write(root.join("source"), "initial").unwrap();
    fs::write(root.join("worktree.prd.json"),r#"{"tasks":[{"id":"T","device_phase":{"mode":"session","platform":"android","serial":"reserved","package":"example.dev"}}]}"#).unwrap();
    let git = |args: &[&str]| {
        assert!(Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success())
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "-qm",
        "fixture",
    ]);
    let adb = root.join("adb");
    fs::write(
        &adb,
        r#"#!/bin/sh
set -eu
test "$1 $2 $3" = "-s reserved shell"
case "$4" in
 pm) test "$6" = example.dev; echo package:/device/base.apk ;;
 sha256sum) test "$5" = /device/base.apk; sha256sum installed.apk ;;
 *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&adb, fs::Permissions::from_mode(0o755)).unwrap();
    let invoke = |attempt: &str, args: &[&str], ok: bool| {
        let out = Command::new(env!("CARGO_BIN_EXE_macc"))
            .current_dir(root)
            .env(
                "PATH",
                format!("{}:{}", root.display(), std::env::var("PATH").unwrap()),
            )
            .env("MACC_DEVICE_TASK", "T")
            .env("MACC_DEVICE_ATTEMPT", attempt)
            .arg("device-validation")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.success(),
            ok,
            "{:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    invoke(
        "1",
        &[
            "build",
            "--serial",
            "reserved",
            "--package",
            "example.dev",
            "--apk",
            "out.apk",
            "--",
            "sh",
            "-c",
            "cp source out.apk && cp out.apk installed.apk",
        ],
        true,
    );
    invoke("1", &["verify"], false);
    invoke("1", &["replay", "--", "true"], true);
    invoke("1", &["verify"], true);
    invoke("2", &["verify"], false);
    invoke(
        "1",
        &[
            "build",
            "--serial",
            "reserved",
            "--package",
            "example.dev",
            "--apk",
            "out.apk",
            "--",
            "false",
        ],
        false,
    );
    invoke("1", &["verify"], false);
    invoke("1", &["replay", "--", "true"], true);
    fs::write(root.join("installed.apk"), "other worker").unwrap();
    invoke("1", &["verify"], false);
    fs::copy(root.join("out.apk"), root.join("installed.apk")).unwrap();
    invoke(
        "1",
        &["replay", "--", "sh", "-c", "echo replaced > installed.apk"],
        false,
    );
    fs::copy(root.join("out.apk"), root.join("installed.apk")).unwrap();
    invoke("1", &["verify"], false);
    invoke("1", &["replay", "--", "true"], true);
    fs::write(root.join("source"), "edited").unwrap();
    invoke("1", &["verify"], false);
    invoke(
        "1",
        &[
            "build",
            "--serial",
            "reserved",
            "--package",
            "example.dev",
            "--apk",
            "out.apk",
            "--",
            "true",
        ],
        false,
    );
}
