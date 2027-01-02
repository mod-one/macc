//! Reopen a partial result in a fresh private clone on every technical retry.
use super::*;

pub(super) fn blob(path: &Path, tree: &str, name: &str) -> Result<String> {
    // The usual Git text helper trims whitespace, shifting conflict positions
    // and changing the bytes used to protect earlier resolutions.
    let out = crate::git::run_git_output_mapped(
        path,
        &["cat-file", "blob", &format!("{tree}:{name}")],
        "read conflict input",
    )?;
    if !out.status.success() {
        return Err(checkout::failure(&out, "Cannot read conflict input"));
    }
    String::from_utf8(out.stdout).map_err(|_| {
        MaccError::Validation(format!("MACC-REPAIR-CONFLICT: non-text conflict at {name}"))
    })
}

fn blocks(text: &str) -> Option<Vec<&str>> {
    let mut result = Vec::new();
    let mut start = None;
    let mut separator = false;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with("<<<<<<<") {
            if !line.starts_with("<<<<<<< ") || start.replace(offset).is_some() {
                return None;
            }
            separator = false;
        } else if line.trim_end() == "=======" {
            if separator || start.is_none() {
                return None;
            }
            separator = true;
        } else if line.starts_with(">>>>>>>") {
            if !separator || !line.starts_with(">>>>>>> ") {
                return None;
            }
            result.push(&text[start.take()?..offset + line.len()]);
        }
        offset += line.len();
    }
    start.is_none().then_some(result)
}

/// A pending result may remove blocks, but may not rewrite, add or reorder
/// the choices presented by Git. A malformed response must remain retryable.
pub(super) fn progress(path: &Path, before: &str, after: &str, names: &[String]) -> Result<bool> {
    let mut reduced = false;
    for name in names {
        let prior = blob(path, before, name)?;
        let candidate = blob(path, after, name)?;
        let (Some(old), Some(new)) = (blocks(&prior), blocks(&candidate)) else {
            return Ok(false);
        };
        reduced |= new.len() < old.len();
        let mut old = old.into_iter();
        if !new.into_iter().all(|block| old.any(|b| b == block)) {
            return Ok(false);
        }
    }
    Ok(reduced)
}

pub(super) fn remaining(
    path: &Path,
    tree: &str,
    paths: &[String],
) -> Result<Vec<(String, Vec<usize>)>> {
    let mut pending = Vec::new();
    for name in paths {
        let text = blob(path, tree, name)?;
        let mut lines = Vec::new();
        let mut open = false;
        for (i, line) in text.lines().enumerate() {
            if line.starts_with("<<<<<<<") {
                lines.push(i + 1);
                open = true;
            } else if line.starts_with(">>>>>>>") || line == "=======" {
                if !open {
                    lines.push(i + 1);
                }
                if line.starts_with(">>>>>>>") {
                    open = false;
                }
            }
        }
        if !lines.is_empty() {
            pending.push((name.clone(), lines));
        }
    }
    Ok(pending)
}

pub(super) fn check_delta(
    path: &Path,
    original: &str,
    observed: &str,
    allowed: &[String],
) -> Result<()> {
    let changed = git(
        path,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            original,
            observed,
        ],
    )?;
    if let Some(name) = changed
        .split_terminator('\0')
        .find(|n| !allowed.iter().any(|a| a == n))
    {
        return Err(MaccError::Validation(format!(
            "MACC-REPAIR-CONFLICT: resolver changed unauthorized path {name:?}"
        )));
    }
    Ok(())
}

pub(super) fn refusal(
    stage: &str,
    pending: &[(String, Vec<usize>)],
    backup: &str,
    saved: Option<&str>,
) -> MaccError {
    let details = pending
        .iter()
        .map(|(name, lines)| {
            let positions = lines
                .iter()
                .take(6)
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(",");
            format!("{name}:{positions} ({} unresolved)", lines.len())
        })
        .collect::<Vec<_>>()
        .join(", ");
    let retained = saved
        .map(|name| format!(" Partial resolution saved at {name}."))
        .unwrap_or_default();
    MaccError::Validation(format!("MACC-REPAIR-CONFLICT: {stage} has unresolved paths {details}.{retained} Work preserved at {backup}"))
}

/// Subsequent calls may complete marked regions, never rewrite earlier
/// resolutions in another region of the same file.
pub(super) fn preserves_resolutions(before: &str, after: &str) -> bool {
    let mut fixed = vec![String::new()];
    let mut inside = false;
    for line in before.split_inclusive('\n') {
        if line.starts_with("<<<<<<< ") {
            if inside {
                return false;
            }
            inside = true;
        } else if line.starts_with(">>>>>>> ") {
            if !inside {
                return false;
            }
            inside = false;
            fixed.push(String::new());
        } else if !inside {
            fixed.last_mut().unwrap().push_str(line);
        }
    }
    if inside || fixed.len() < 2 {
        return before == after;
    }
    let Some(mut middle) = after
        .strip_prefix(&fixed[0])
        .and_then(|s| s.strip_suffix(fixed.last().unwrap()))
    else {
        return false;
    };
    for section in &fixed[1..fixed.len() - 1] {
        let Some((_, tail)) = middle.split_once(section) else {
            return false;
        };
        middle = tail;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retries_must_keep_resolved_regions_in_the_same_file() {
        let block = "<<<<<<< left\na\n=======\nb\n>>>>>>> right\n";
        let input = format!("before\n{block}already reconciled\n{block}after\n");
        assert!(preserves_resolutions(
            &input,
            "before\nfixed\nalready reconciled\nfixed\nafter\n"
        ));
        assert!(!preserves_resolutions(
            &input,
            "before\nfixed\nfixed\nafter\n"
        ));
    }
}
