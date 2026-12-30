//! Prepare a published repair against one retained assignment. Never turn
//! worker edits into a new reference commit or replay publication authority.
use super::*;
use crate::coordinator::decisions::{IntegratedRepair, RepairBinding};

pub struct Published {
    plan: Advance,
    owner: String,
    binding: RepairBinding,
}

// Keep the receipt with this linked checkout even if the process exits
// after advancing its branch but before recording the binding in the registry.
fn receipt(worker: &Path, owner: &str) -> Result<std::path::PathBuf> {
    let path = Path::new(&git(worker, &["rev-parse", "--absolute-git-dir"])?)
        .join(format!("macc-published-{owner}.json"));
    crate::persistent::no_symlink(&path)?;
    Ok(path)
}

fn prior(worker: &Path, owner: &str) -> Result<Option<RepairBinding>> {
    match std::fs::read(receipt(worker, owner)?) {
        Ok(raw) => serde_json::from_slice(&raw)
            .map(Some)
            .map_err(crate::persistent::error),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(crate::persistent::error(e)),
    }
}

impl Published {
    pub async fn preview(
        root: &Path,
        task: &mut Task,
        reference: &str,
        candidate: &str,
        paths: &[String],
        resolver: Option<&dyn ConflictResolver>,
    ) -> Result<Self> {
        task.require_released()?;
        let (worker, target) = {
            let _locks = super::super::worktree_roles::retained_locks(root, task)?;
            super::super::worktree_recovery::recover_reserved(root, task)?;
            let (path, _, _guard) = owned_worker(root, task)?;
            (
                path.to_owned(),
                git(
                    root,
                    &["rev-parse", "--verify", &format!("refs/heads/{reference}")],
                )?,
            )
        };
        let mut binding = RepairBinding {
            candidate: candidate.into(),
            revision: target.clone(),
            paths: paths.to_vec(),
            integrated: None,
        };
        binding.verify_files(root, &target)?;
        if git(root, &["merge-base", candidate, &target])? != candidate {
            return Err(MaccError::Validation(
                "Repair is absent from the reference".into(),
            ));
        }
        let plan = Advance::plan(&worker, &target, "published", false, resolver).await?;
        binding.revision = plan.base.clone();
        let owner = super::super::control::task_revision(task)?;
        if plan.base == plan.head {
            let saved = match RepairBinding::from_task(task)?.filter(|b| b.candidate == candidate) {
                Some(saved) => Some(saved),
                None => prior(&worker, &owner)?,
            };
            if let Some(saved) = saved.filter(|b| {
                b.candidate == candidate
                    && b.paths == paths
                    && b.revision == plan.head
                    && b.integrated.as_ref().is_some_and(|r| r.reference == target)
            }) {
                saved.verify_worker(&worker)?;
                return Ok(Self {
                    owner,
                    plan,
                    binding: saved,
                });
            }
        }
        for layer in [&plan.base, &plan.next_index, &plan.merged] {
            let mut args = vec![
                "--literal-pathspecs",
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                candidate,
                layer,
                "--",
            ];
            args.extend(paths.iter().map(String::as_str));
            if !git(&worker, &args)?.is_empty() {
                if plan.base == plan.head {
                    return Err(MaccError::Validation("Published paths changed on an already integrated worker without a verified handoff".into()));
                }
                binding.integrated = Some(IntegratedRepair {
                    reference: target,
                    index: plan.next_index.clone(),
                    content: plan.merged.clone(),
                });
                break;
            }
        }
        Ok(Self {
            owner,
            plan,
            binding,
        })
    }

    pub fn binding(&self) -> &RepairBinding {
        &self.binding
    }
    pub fn original(&self) -> &str {
        self.plan.backup()
    }
    pub fn needs_validation(&self) -> bool {
        self.binding.integrated.is_some() && self.plan.base != self.plan.head
    }

    pub fn checkout(&self, root: &Path, dest: &Path) -> Result<()> {
        merge::clone_at(root, dest, &self.plan.target)?;
        git(
            dest,
            &[
                "read-tree",
                "-m",
                "-u",
                &self.plan.target,
                &self.plan.merged,
            ],
        )?;
        if crate::git::worktree_content_tree(dest)? != self.plan.merged
            || git(dest, &["write-tree"])? != self.plan.merged
        {
            return Err(MaccError::Validation(
                "Worker preview differs from planned content".into(),
            ));
        }
        Ok(())
    }

    pub fn install(self, root: &Path, task: &Task, reference: &str) -> Result<RepairBinding> {
        if self.owner != super::super::control::task_revision(task)? {
            return Err(MaccError::Validation(
                "Retained assignment changed during validation".into(),
            ));
        }
        let _locks = super::super::worktree_roles::retained_locks(root, task)?;
        let worker = Path::new(
            task.worktree_path()
                .ok_or_else(|| MaccError::Validation("Missing retained worker".into()))?,
        );
        let revision = reconcile_inner(
            root,
            task,
            reference,
            Some(&self.plan.head),
            None,
            Some(Preview::Published(&self.plan)),
            |_| {
                if self.needs_validation() {
                    crate::atomic_write(
                        &crate::ProjectPaths::from_root(root),
                        &receipt(worker, &self.owner)?,
                        &serde_json::to_vec(&self.binding).map_err(crate::persistent::error)?,
                    )?;
                }
                Ok(())
            },
        )?;
        if revision != self.binding.revision {
            return Err(MaccError::Validation(
                "Unexpected installed repair revision".into(),
            ));
        }
        self.binding.verify_worker(worker)?;
        Ok(self.binding)
    }
}
