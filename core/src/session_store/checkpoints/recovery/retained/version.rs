//! Inspect HEAD, the index and working bytes independently.
use super::{error, git_state, Path, Result, CODE, LIMIT};
use std::fs;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Blob {
    pub(super) mode: String,
    pub(super) oid: String,
}

type Entry = Option<Blob>;

fn entry(root: &Path, args: &[&str], tree: bool) -> Result<Entry> {
    let output = git_state::text(root, args)?;
    if output.is_empty() {
        return Ok(None);
    }
    let fields = output
        .split_once('\t')
        .map(|(header, _)| header)
        .unwrap_or("");
    let fields: Vec<_> = fields.split_whitespace().collect();
    match fields.as_slice() {
        [mode, kind, oid] if tree && *kind == "blob" && matches!(*mode, "100644" | "100755") => {
            Ok(Some(Blob {
                mode: mode.to_string(),
                oid: oid.to_string(),
            }))
        }
        [mode, oid, "0"] if !tree && matches!(*mode, "100644" | "100755") => Ok(Some(Blob {
            mode: mode.to_string(),
            oid: oid.to_string(),
        })),
        _ => Err(error(format!(
            "{CODE}: unsupported or unmerged retained Git entry in {}",
            root.display()
        ))),
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct Version {
    pub(super) base: Entry,
    pub(super) index: Entry,
    pub(super) work: Entry,
}

impl Version {
    pub(super) fn read(root: &Path, name: &str) -> Result<Self> {
        if name.chars().any(char::is_control) {
            return Err(error("Invalid retained filename"));
        }
        crate::project_ownership::validate_path(&crate::ProjectPaths::from_root(root), name)?;
        let base = entry(
            root,
            &["--literal-pathspecs", "ls-tree", "-z", "HEAD", "--", name],
            true,
        )?;
        let index = entry(
            root,
            &[
                "--literal-pathspecs",
                "ls-files",
                "--stage",
                "-z",
                "--",
                name,
            ],
            false,
        )?;
        let work = match fs::symlink_metadata(root.join(name)) {
            Ok(meta) if meta.is_file() && meta.len() <= LIMIT => {
                #[cfg(unix)]
                let executable = {
                    use std::os::unix::fs::PermissionsExt;
                    meta.permissions().mode() & 0o111 != 0
                };
                #[cfg(not(unix))]
                let executable = index.as_ref().is_some_and(|b| b.mode == "100755");
                Some(Blob {
                    mode: if executable { "100755" } else { "100644" }.into(),
                    oid: git_state::text(root, &["hash-object", "--no-filters", "--", name])?,
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(error(e.to_string())),
            _ => {
                return Err(error(format!(
                    "Retained path {name} must be a bounded regular file"
                )))
            }
        };
        Ok(Self { base, index, work })
    }

    pub(super) fn integrated_in(&self, dest: &Self) -> bool {
        self.same_work(dest)
            || (self.work == dest.work
                && dest.work == dest.base
                && dest.index == dest.base
                && (self.index == self.base || self.index == self.work))
    }

    pub(super) fn same_work(&self, other: &Self) -> bool {
        self.work == other.work && self.index == other.index
    }
}
