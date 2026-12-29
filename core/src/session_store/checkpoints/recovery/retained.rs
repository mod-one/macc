//! Three-way transfer of retained Git entries. The source checkout stays intact.
use super::*;
use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    process::Stdio,
};

const LIMIT: u64 = 64 * 1024 * 1024;

mod index;
mod version;
use version::Version;

pub(super) fn matches(source: &Path, target: &Path, changed: &[String]) -> Result<bool> {
    for name in changed {
        if !Version::read(source, name)?.integrated_in(&Version::read(target, name)?) {
            return Ok(false);
        }
    }
    Ok(true)
}

// Limit and redact operator-visible diffs, including staged-only conflicts.
fn diff(root: &Path, args: &[&str]) -> String {
    let Ok(index) = crate::git::EvidenceIndex::copy(root) else {
        return String::new();
    };
    let Ok(mut child) = crate::session_store::checkpoints::git_state::evidence_command()
        .env("GIT_INDEX_FILE", index.path())
        .current_dir(root)
        .arg("--literal-pathspecs")
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--unified=2",
        ])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return String::new();
    };
    let mut bytes = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let _ = stdout.take(4096).read_to_end(&mut bytes);
    }
    let _ = child.wait();
    crate::save::redact_secrets_in_text(&String::from_utf8_lossy(&bytes))
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

pub(super) struct Transfer {
    source: PathBuf,
    target: PathBuf,
    name: String,
    from: Version,
    before: Version,
    index_patch: Option<tempfile::NamedTempFile>,
}

pub(super) fn prepare(source: &Path, target: &Path) -> Result<Vec<Transfer>> {
    let mut plan = Vec::new();
    let mut total_bytes = 0u64;
    for name in git_state::changed_paths(source)? {
        let from = Version::read(source, &name)?;
        let before = Version::read(target, &name)?;
        if from.integrated_in(&before) {
            plan.push(Transfer {
                source: source.into(),
                target: target.into(),
                name,
                from,
                before,
                index_patch: None,
            });
            continue;
        }
        if name
            .split('/')
            .any(|p| matches!(p, ".macc" | ".git" | ".env") || p.starts_with(".env."))
            || matches!(name.as_str(), "performer.sh" | "worktree.prd.json")
        {
            return Err(error(format!(
                "{CODE}: protected retained path {name} requires reviewed integration"
            )));
        }
        // Each layer must be either pristine or already transferred (crash/retry).
        if from.base != before.base
            || (before.work != from.work && before.work != before.base)
            || (before.index != from.index && before.index != before.base)
        {
            let disk = diff(
                target,
                &[
                    "--no-index",
                    "--",
                    &name,
                    &source.join(&name).to_string_lossy(),
                ],
            );
            let staged = diff(target, &["--cached", "HEAD", "--", &name]);
            let source_index = diff(source, &["--cached", "HEAD", "--", &name]);
            return Err(error(format!("{CODE}: {name} conflicts. Retained work: {}. Resume destination: {}. Both preserved.\n{disk}{staged}{source_index}",source.display(),target.display())));
        }
        let index_patch = (before.index != from.index)
            .then(|| index::prepare(source, target, &name))
            .transpose()?;
        if let Some(patch) = &index_patch {
            total_bytes += patch
                .as_file()
                .metadata()
                .map_err(|e| error(e.to_string()))?
                .len();
        }
        if from.work.is_some() {
            total_bytes += fs::metadata(source.join(&name))
                .map_err(|e| error(e.to_string()))?
                .len();
        }
        if total_bytes > LIMIT {
            return Err(error(
                "Retained transfer exceeds 64 MiB; reviewed integration required",
            ));
        }
        plan.push(Transfer {
            source: source.into(),
            target: target.into(),
            name,
            from,
            before,
            index_patch,
        });
    }
    Ok(plan)
}

impl Transfer {
    pub(super) fn destination(&self) -> PathBuf {
        self.target.join(&self.name)
    }

    pub(super) fn compatible(&self, other: &Self) -> bool {
        self.from == other.from && self.before == other.before
    }

    pub(super) fn copy(self) -> Result<Option<Value>> {
        let current = Version::read(&self.target, &self.name)?;
        if Version::read(&self.source, &self.name)? != self.from || current != self.before {
            return Err(error(format!(
                "{CODE}: {} changed during transfer; inspect both workers before resuming",
                self.name
            )));
        }
        if self.from.integrated_in(&current) {
            return Ok(None);
        }
        let destination = self.target.join(&self.name);
        if current.work != self.from.work {
            if let Some(blob) = &self.from.work {
                let parent = destination.parent().unwrap();
                fs::create_dir_all(parent).map_err(|e| error(e.to_string()))?;
                let mut temp =
                    tempfile::NamedTempFile::new_in(parent).map_err(|e| error(e.to_string()))?;
                let source = fs::File::open(self.source.join(&self.name))
                    .map_err(|e| error(e.to_string()))?;

                std::io::copy(&mut source.take(LIMIT + 1), temp.as_file_mut())
                    .map_err(|e| error(e.to_string()))?;
                temp.flush().map_err(|e| error(e.to_string()))?;
                if git_state::text(
                    &self.target,
                    &[
                        "hash-object",
                        "--no-filters",
                        "--",
                        &temp.path().to_string_lossy(),
                    ],
                )? != blob.oid
                {
                    return Err(error("Retained source changed during copy"));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = if current.work.is_some() {
                        fs::metadata(&destination)
                            .map_err(|e| error(e.to_string()))?
                            .permissions()
                            .mode()
                            & 0o666
                    } else {
                        0o600
                    };
                    let mode = if blob.mode == "100755" {
                        mode | ((mode & 0o444) >> 2) | 0o100
                    } else {
                        mode
                    };
                    temp.as_file()
                        .set_permissions(fs::Permissions::from_mode(mode))
                        .map_err(|e| error(e.to_string()))?;
                }
                temp.as_file()
                    .sync_all()
                    .map_err(|e| error(e.to_string()))?;
                if Version::read(&self.target, &self.name)? != current {
                    return Err(error("Retained destination changed during copy"));
                }
                if current.work.is_some() {
                    temp.persist(&destination)
                } else {
                    temp.persist_noclobber(&destination)
                }
                .map_err(|e| error(e.to_string()))?;
            } else {
                fs::remove_file(destination).map_err(|e| error(e.to_string()))?;
            }
        }
        if current.index != self.from.index {
            if let Some(patch) = &self.index_patch {
                index::apply(&self.target, patch, false)?;
            }
        }
        if !Version::read(&self.target, &self.name)?.same_work(&self.from) {
            return Err(error("Transferred work differs from the planned source"));
        }
        Ok(Some(
            json!({"source":self.source,"destination":self.target,"path":self.name,"worktree_blob":self.from.work.map(|b| b.oid),"source_preserved":true,"staged":self.index_patch.is_some(),"committed":false}),
        ))
    }
}
