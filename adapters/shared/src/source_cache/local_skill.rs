//! Capture exactly the selected working-tree files once, for both planning and lock receipts.
use super::*;
use macc_core::resolve::Selection;
use std::io::ErrorKind;

pub(crate) fn snapshot(
    paths: &ProjectPaths,
    source: &Source,
    root: &Path,
    selection: &Selection,
) -> Result<Option<(PathBuf, SourceProvenance)>> {
    let skill = std::path::absolute(root.join(&selection.subpath))
        .map_err(|e| io(root, "resolve local skill path", e))?;
    // A linked worktree has a .git file rather than a directory.
    let Some(repository) = skill.ancestors().find(|dir| dir.join(".git").exists()) else {
        return Ok(None);
    };
    for dir in skill.ancestors().take_while(|dir| *dir != repository) {
        if dir.is_symlink() {
            return Err(MaccError::Validation(format!(
                "Symlinks are not supported: {}",
                dir.display()
            )));
        }
    }
    let listing = macc_core::git::worktree_command(&skill)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--deduplicate",
            "--",
            ".",
        ])
        .output()
        .map_err(|e| io(&skill, "list local skill files", e))?;
    if !listing.status.success() {
        return Err(MaccError::Validation(format!(
            "Cannot list Git skill inventory: {}",
            String::from_utf8_lossy(&listing.stderr).trim()
        )));
    }
    let cache = writable(paths)?.join("local-skills-v1");
    fs::create_dir_all(&cache).map_err(|e| io(&cache, "create local skill cache", e))?;
    let staging = tempfile::tempdir_in(&cache).map_err(|e| io(&cache, "stage local skill", e))?;
    let dest = staging.path().join(&selection.subpath);
    fs::create_dir_all(&dest).map_err(|e| io(&dest, "stage skill directory", e))?;
    for raw in listing
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        let rel = std::str::from_utf8(raw).map_err(|_| {
            MaccError::Validation(
                "Non-UTF-8 skill path cannot be represented in the lockfile".into(),
            )
        })?;
        copy_selected(&skill, &dest, rel)?;
    }
    let hash = digest(staging.path())?;
    let published = cache.join(&hash);
    let _guard = AdvisoryLock::acquire(
        &cache.join(format!("{hash}.lock")),
        Duration::from_secs(30),
        "publish local skill",
    )?;
    if published.exists() {
        if digest(&published)? != hash {
            return Err(MaccError::Validation(format!(
                "Damaged local skill snapshot: {}",
                published.display()
            )));
        }
    } else {
        freeze(staging.path())?;
        fs::rename(staging.path(), &published)
            .map_err(|e| io(&published, "publish local skill snapshot", e))?;
    }
    Ok(Some((
        published,
        SourceProvenance {
            requested: source.clone(),
            resolved: source.clone(),
            cache_key: format!("local-skills-v1/{hash}"),
            tracking_ref: None,
        },
    )))
}

fn copy_selected(skill: &Path, dest: &Path, rel: &str) -> Result<()> {
    if !macc_core::skills_catalog::locking::relative(rel) {
        return Err(MaccError::Validation(format!("Invalid skill path: {rel}")));
    }
    let path = skill.join(rel);
    // An indexed directory may have been replaced by a symlink in the checkout.
    for parent in path
        .ancestors()
        .skip(1)
        .take_while(|p| p.starts_with(skill))
    {
        if parent.is_symlink() {
            return Err(MaccError::Validation(format!(
                "Symlinks are not supported: {rel} (via {})",
                parent.display()
            )));
        }
    }
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(())
        } // tracked, deleted locally
        Err(e) => return Err(io(&path, "inspect selected skill file", e)),
    };
    if meta.is_symlink() {
        return Err(MaccError::Validation(format!(
            "Symlinks are not supported: {rel}"
        )));
    }
    if meta.is_dir() {
        // Git represents an embedded repository as a directory entry, without listing its files.
        return Ok(());
    }
    if !meta.is_file() {
        return Err(MaccError::Validation(format!(
            "Expected a regular skill file: {rel}"
        )));
    }
    let target = dest.join(rel);
    fs::create_dir_all(target.parent().unwrap())
        .map_err(|e| io(&target, "stage skill directory", e))?;
    fs::copy(&path, &target).map_err(|e| io(&path, "stage skill file", e))?;
    Ok(())
}

#[cfg(all(test, unix))]
#[path = "local_skill_tests.rs"]
mod tests;
