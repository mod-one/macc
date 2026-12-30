//! Bounded, read-only operator evidence. Display is never reconciliation authority.
use super::{error, reconcile};
use crate::{MaccError, Result};
use std::{io::Read, path::Path, process::Stdio};

const BYTE_LIMIT: usize = 16 * 1024;
const LINE_LIMIT: usize = 240;
const PATHS: &[&str] = &[
    "--",
    ".",
    ":(top,exclude).macc",
    ":(top,exclude)worktree.prd.json",
];

/// Inspect the resolved worker, checking the existing confirmation token on both
/// sides of the Git reads. Callers must still reconcile with that same token.
pub fn diff(root: &Path, id: &str, expected_sha: &str) -> Result<String> {
    let before = reconcile(root, id, None)?;
    check_digest(&before, expected_sha)?;
    let worker = before["current"]["worktree"]
        .as_str()
        .ok_or_else(|| error("Checkpoint preview has no worker path"))?;
    let revision = before["previous"]["source_revision"]
        .as_str()
        .ok_or_else(|| error("Checkpoint preview has no saved revision"))?;
    let display = worktree_diff(Path::new(worker), revision)?;
    check_digest(&reconcile(root, id, None)?, expected_sha)?;
    Ok(display)
}

fn check_digest(preview: &serde_json::Value, expected: &str) -> Result<()> {
    if expected.is_empty() || preview["current_sha256"].as_str() != Some(expected) {
        return Err(error("Reconciliation source changed; preview again"));
    }
    Ok(())
}

fn worktree_diff(worker: &Path, revision: &str) -> Result<String> {
    if !matches!(revision.len(), 40 | 64) || !revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(error(
            "Checkpoint preview has an invalid saved Git revision",
        ));
    }
    let mut display = format!(
        "Worker: {}\nRead-only Git review (up to {BYTE_LIMIT} bytes / {LINE_LIMIT} lines per section).\n\
         Baselines below are Git revisions/index, NOT the previous checkpoint's dirty bytes.\n\
         Runtime .macc/ and worktree.prd.json are excluded; untracked contents are not displayed.\n\
         Known credential patterns are redacted before display.\n\
         Keeping work refreshes the checkpoint only; qualification remains open.\n",
        safe_text(&worker.to_string_lossy())
    );
    let index = crate::git::EvidenceIndex::copy(worker)?;
    tracked_patches(&mut display, worker, index.path(), Some(revision), PATHS)?;
    let mut args = vec!["ls-files", "--others", "--exclude-standard", "-z"];
    args.extend_from_slice(PATHS);
    section(
        &mut display,
        "Untracked paths (contents not shown)",
        capture(worker, index.path(), &args)?,
        true,
    );
    Ok(display)
}

pub(crate) fn tracked_patches(
    display: &mut String,
    worker: &Path,
    index: &Path,
    saved: Option<&str>,
    paths: &[&str],
) -> Result<()> {
    let committed = saved.map(|revision| {
        (
            "Committed changes: saved revision -> HEAD",
            vec![revision, "HEAD"],
        )
    });
    for (title, revisions) in committed.into_iter().chain([
        ("Staged changes: HEAD -> index", vec!["--cached", "HEAD"]),
        ("Unstaged changes: index -> worktree", vec![]),
    ]) {
        let mut args = vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-renames",
            "--no-relative",
            "--no-exit-code",
            "--submodule=short",
            "--unified=3",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ];
        args.extend(revisions);
        args.extend_from_slice(paths);
        section(display, title, capture(worker, index, &args)?, false);
    }
    Ok(())
}

struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
}

fn capture(worker: &Path, index: &Path, args: &[&str]) -> Result<Capture> {
    let io_error = |source| MaccError::Io {
        path: worker.display().to_string(),
        action: "read checkpoint Git diff".into(),
        source,
    };
    let mut child = crate::git::worktree_command(worker)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
        ])
        .args(args)
        .env("GIT_INDEX_FILE", index)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(io_error)?;
    let stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    // Drain stderr concurrently so a noisy failure cannot fill the pipe. Keep
    // only a bounded prefix, and terminate Git as soon as stdout exceeds budget.
    let diagnostic = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buffer = [0; 1024];
        loop {
            let n = stderr.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..n.min(4096 - bytes.len())]);
        }
        Ok::<_, std::io::Error>(bytes)
    });
    let mut bytes = Vec::new();
    let read = stdout.take((BYTE_LIMIT + 1) as u64).read_to_end(&mut bytes);
    let truncated = bytes.len() > BYTE_LIMIT;
    if truncated || read.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(io_error);
    let stderr = diagnostic
        .join()
        .map_err(|_| error("Checkpoint Git diagnostic reader failed"))?
        .map_err(io_error)?;
    read.map_err(io_error)?;
    if !status?.success() && !truncated {
        return Err(MaccError::Git {
            operation: "read checkpoint diff".into(),
            message: safe_text(&String::from_utf8_lossy(&stderr)),
        });
    }
    bytes.truncate(BYTE_LIMIT);
    Ok(Capture { bytes, truncated })
}

fn section(display: &mut String, title: &str, capture: Capture, paths: bool) {
    display.push_str(&format!("\n=== {title} ===\n"));
    if !paths && capture.bytes.contains(&0) {
        display.push_str("[Binary data detected. Patch contents omitted.]\n");
        return;
    }
    let separator = if paths { 0 } else { b'\n' };
    let mut rows = capture.bytes.split(|b| *b == separator).peekable();
    let mut count = 0;
    let mut truncated = capture.truncated;
    while let Some(row) = rows.next() {
        if row.is_empty() && rows.peek().is_none() {
            break;
        }
        if count == LINE_LIMIT {
            truncated = true;
            break;
        }
        // Never present a partially captured filename as a complete path.
        if paths && capture.truncated && rows.peek().is_none() {
            break;
        }
        let text = String::from_utf8_lossy(row);
        display.push_str(&if paths {
            format!("\"{}\"", safe_text(&text))
        } else {
            safe_text(&text)
        });
        display.push('\n');
        count += 1;
    }
    if truncated {
        display.push_str("[TRUNCATED: review the remaining changes locally before confirming.]\n");
    } else if count == 0 {
        display.push_str("(none)\n");
    }
}

fn safe_text(text: &str) -> String {
    crate::save::redact_secrets_in_text(text)
        .chars()
        .flat_map(char::escape_debug)
        .collect()
}

#[cfg(test)]
mod tests;
