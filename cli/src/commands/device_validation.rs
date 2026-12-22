//! Bind a successful build/deploy and a physical replay to the same worker.
use macc_core::{
    coordinator::device_validation::{apk_digest, source},
    MaccError, ProjectPaths, Result,
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Debug, clap::Subcommand)]
pub enum Action {
    /// Run the project's build and deploy command and attest its output.
    Build {
        #[arg(long)]
        serial: String,
        #[arg(long)]
        package: String,
        #[arg(long)]
        apk: PathBuf,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// Run the physical checks bracketed by source and installed APK checks.
    Replay {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// Recheck the latest replay in this attempt before allowing success.
    Verify,
}
#[derive(Serialize, Deserialize)]
struct Receipt {
    attempt: String,
    task: String,
    serial: String,
    package: String,
    apk: PathBuf,
    sha256: String,
    candidate: String,
    replayed: bool,
}

fn error(e: impl std::fmt::Display) -> MaccError {
    MaccError::Validation(format!("Android candidate: {e}"))
}

fn adb(serial: &str, args: &[&str]) -> Result<String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(error)?;
    rt.block_on(async {
        let mut cmd = tokio::process::Command::new("adb");
        cmd.args(["-s", serial, "shell"])
            .args(args)
            .kill_on_drop(true);
        let out = tokio::time::timeout(std::time::Duration::from_secs(20), cmd.output())
            .await
            .map_err(error)?
            .map_err(error)?;
        if !out.status.success() {
            return Err(error(String::from_utf8_lossy(&out.stderr)));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    })
}

fn installed(
    serial: &str,
    package: &str,
    read: impl Fn(&str, &[&str]) -> Result<String>,
) -> Result<String> {
    if serial.is_empty()
        || package.is_empty()
        || !package
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._".contains(&b))
    {
        return Err(error("Invalid device or package"));
    }
    let paths = read(serial, &["pm", "path", package])?;
    let path = paths
        .strip_prefix("package:")
        .filter(|p| {
            p.starts_with('/')
                && p.ends_with(".apk")
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/-._=+~".contains(&b))
        })
        .ok_or_else(|| error("Expected exactly one installed APK; missing or split package"))?;
    let digest = read(serial, &["sha256sum", path])?;
    let hash = digest
        .split_whitespace()
        .next()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| error("Invalid installed APK digest"))?;
    Ok(hash.to_ascii_lowercase())
}

fn execute(root: &Path, cmd: &[OsString]) -> Result<()> {
    let status = Command::new(&cmd[0])
        .args(&cmd[1..])
        .current_dir(root)
        .status()
        .map_err(error)?;
    if !status.success() {
        return Err(error(format!("Command failed ({status})")));
    }
    Ok(())
}

pub fn run(root: &Path, action: &Action) -> Result<()> {
    let attempt =
        std::env::var("MACC_DEVICE_ATTEMPT").map_err(|_| error("No active worker attempt"))?;
    let task_id = std::env::var("MACC_DEVICE_TASK").map_err(error)?;
    let prd: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("worktree.prd.json")).map_err(error)?)
            .map_err(error)?;
    let task = prd["tasks"]
        .as_array()
        .and_then(|a| a.iter().find(|t| t["id"] == task_id))
        .ok_or_else(|| error("Missing assigned task"))?;
    let path = root.join(".macc/device-validation.json");
    let save = |receipt: &Receipt| {
        macc_core::atomic_write(
            &ProjectPaths::from_root(root),
            &path,
            &serde_json::to_vec_pretty(receipt).map_err(error)?,
        )
    };
    let candidate_apk = |path: &Path| -> Result<PathBuf> {
        let local = path.canonicalize().map_err(error)?;
        if !local.starts_with(root.canonicalize().map_err(error)?) || !local.is_file() {
            return Err(error(
                "APK must be an output file inside the assigned worker",
            ));
        }
        Ok(local)
    };
    let verify = |r: &Receipt| -> Result<()> {
        if candidate_apk(&r.apk)? != r.apk {
            return Err(error("Worker APK path changed"));
        }
        if r.attempt != attempt || r.task != task_id || r.candidate != source(root, task)? {
            return Err(error(
                "Worker attempt or candidate changed; rebuild and replay",
            ));
        }
        if apk_digest(&r.apk)? != r.sha256 || installed(&r.serial, &r.package, adb)? != r.sha256 {
            return Err(error(
                "Installed APK differs from the worker build; redeploy and replay",
            ));
        }
        Ok(())
    };
    if let Action::Build {
        apk,
        serial,
        package,
        command,
    } = action
    {
        let phase = &task["device_phase"];
        if phase["serial"].as_str().is_some_and(|v| v != serial)
            || phase["package"].as_str().is_some_and(|v| v != package)
        {
            return Err(error("Device or package differs from the PRD"));
        }
        let apk = root.join(apk);
        let candidate = source(root, task)?;
        let prior = std::fs::metadata(&apk).and_then(|m| m.modified()).ok();
        // A failed deployment must never leave a successful replay usable.
        let mut previous = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Receipt>(&b).ok());
        if let Some(pending) = previous.as_mut() {
            pending.replayed = false;
            save(pending)?;
        }
        execute(root, command)?;
        let apk = candidate_apk(&apk)?;
        let sha256 = apk_digest(&apk)?;
        if prior
            == Some(
                std::fs::metadata(&apk)
                    .and_then(|m| m.modified())
                    .map_err(error)?,
            )
        {
            let previous =
                previous.ok_or_else(|| error("Unbound cached APK; request a fresh build"))?;
            if previous.sha256 != sha256
                || previous.candidate != candidate
                || previous.task != task_id
            {
                return Err(error("Cached APK has no matching build for this source"));
            }
        }
        let receipt = Receipt {
            attempt: attempt.clone(),
            task: task_id.clone(),
            serial: serial.clone(),
            package: package.clone(),
            apk,
            sha256,
            candidate,
            replayed: false,
        };
        verify(&receipt)?;
        return save(&receipt);
    }
    let mut receipt: Receipt = serde_json::from_slice(&std::fs::read(&path).map_err(|_| {
        error("Missing build receipt; run macc device-validation build and replay")
    })?)
    .map_err(error)?;
    verify(&receipt)?;
    if let Action::Replay { command } = action {
        receipt.replayed = false;
        save(&receipt)?;
        execute(root, command)?;
        verify(&receipt)?;
        receipt.replayed = true;
        save(&receipt)?;
    }
    if !receipt.replayed {
        return Err(error("No successful physical replay for this candidate"));
    }
    println!(
        "Verified {} {} {} SHA-256 {}",
        receipt.task, receipt.serial, receipt.package, receipt.sha256
    );
    Ok(())
}

#[test]
fn device_check_targets_one_package_on_one_serial() {
    let digest = "a".repeat(64);
    assert_eq!(
        installed("device", "app.test", |serial, args| {
            assert_eq!(serial, "device");
            match args {
                ["pm", "path", "app.test"] => Ok("package:/data/app/~~abc==/base.apk".into()),
                ["sha256sum", "/data/app/~~abc==/base.apk"] => Ok(format!("{digest}  file")),
                _ => panic!(),
            }
        })
        .unwrap(),
        digest
    );
    for result in [
        "",
        "package:/base.apk\npackage:/split.apk",
        "package:/data/evil;cmd.apk",
    ] {
        assert!(installed("device", "app.test", |_, _| Ok(result.into())).is_err());
    }
}
