//! Preserve the staged blob and its mode even for a partially staged file.
use super::{error, Path, Result, CODE};
use std::process::Command;

pub(super) fn prepare(source: &Path, target: &Path, name: &str) -> Result<tempfile::NamedTempFile> {
    let patch = tempfile::NamedTempFile::new().map_err(|e| error(e.to_string()))?;
    let out = crate::session_store::checkpoints::git_state::evidence_command()
        .current_dir(source)
        .arg("--literal-pathspecs")
        .args([
            "diff",
            "--cached",
            "--binary",
            "--full-index",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "HEAD",
            "--",
            name,
        ])
        .stdout(patch.reopen().map_err(|e| error(e.to_string()))?)
        .output()
        .map_err(|e| error(e.to_string()))?;
    if !out.status.success() {
        return Err(error(String::from_utf8_lossy(&out.stderr)));
    }
    apply(target, &patch, true)?;
    Ok(patch)
}

pub(super) fn apply(target: &Path, patch: &tempfile::NamedTempFile, check: bool) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.current_dir(target)
        .args(["apply", "--cached", "--binary", "--whitespace=nowarn"]);
    if check {
        cmd.arg("--check").env("GIT_OPTIONAL_LOCKS", "0");
    }
    let out = cmd
        .arg(patch.path())
        .output()
        .map_err(|e| error(e.to_string()))?;
    if !out.status.success() {
        return Err(error(format!(
            "{CODE}: retained index transfer: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    Ok(())
}
