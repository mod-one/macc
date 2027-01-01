//! An assigned checkout protects files. Only a live invocation owns execution.
use super::{
    model::{Task, TaskRegistry},
    runtime::LaunchedGroup,
    RuntimeStatus,
};
use crate::{prd_queue::reporting::RESOURCE_WAIT, MaccError, Result};
use std::{path::Path, time::Duration};

pub(crate) fn process_active(task: &Task) -> Result<bool> {
    let rt = &task.task_runtime;
    // A generation-bound group is authoritative for its leader even if the
    // kernel has recycled the numeric PID since the previous run.
    let independent_pid = rt.pid.filter(|&pid| {
        rt.performer_group
            .as_ref()
            .is_none_or(|g| i64::from(g.leader) != pid)
    });
    if [independent_pid, rt.merge_worker_pid]
        .into_iter()
        .flatten()
        .any(super::helpers::is_pid_running)
    {
        return Ok(true);
    }
    if let Some(group) = &rt.performer_group {
        return group.has_live_members();
    }
    // Registries predating generation-bound groups have only the PGID.
    #[cfg(unix)]
    if let Some(pgid) = rt
        .process_group_id
        .and_then(|id| i32::try_from(id).ok())
        .filter(|id| *id > 1)
    {
        // SAFETY: signal zero checks existence and never signals a process.
        return Ok(unsafe { libc::killpg(pgid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH));
    }
    Ok(false)
}

/// Process liveness and task liveness differ when a worker has been reused.
/// No PID-only fallback for the Live view: the same number can be recycled.
impl Task {
    pub fn live_performer(&self) -> bool {
        let rt = &self.task_runtime;
        let (Some(group), Some(claim), Some(run), Some(epoch)) = (
            &rt.performer_group,
            &rt.claim_id,
            &rt.run_id,
            rt.coordinator_epoch,
        ) else {
            return false;
        };
        if !self.is_active()
            || self.runtime_status() != RuntimeStatus::Running
            || group.scope != super::runtime::Scope::PerformerGroup
            || rt.pid != Some(group.leader.into())
            || claim.is_empty()
            || run.is_empty()
            || epoch <= 0
        {
            return false;
        }
        #[cfg(target_os = "linux")]
        return group
            .matches_launch(&[
                format!("MACC_EVENT_TASK_ID={}", self.id),
                format!("MACC_CLAIM_ID={claim}"),
                format!("COORDINATOR_RUN_ID={run}"),
                format!("COORDINATOR_EPOCH={epoch}"),
            ])
            .unwrap_or(false);
        #[cfg(not(target_os = "linux"))]
        group.is_running().unwrap_or(false)
    }
}

/// A dead launcher alone does not release a worker. Check remaining writers
/// before the recovery sweep inspects Git or changes an assignment.
pub(crate) fn occupied(root: &Path, task: &Task) -> Result<bool> {
    Ok(process_active(task)?
        || super::control_plane::phase_owner::busy(root, task)?
        || crate::session_store::checkpoints::task_busy(root, &task.id)?
        || task
            .worktree_path()
            .map(|w| crate::session_store::worktree_leased(root, w))
            .transpose()?
            .unwrap_or(false))
}

pub(crate) fn idle(task: &Task) -> bool {
    !task.is_active()
        && !matches!(
            task.runtime_status(),
            RuntimeStatus::Running | RuntimeStatus::Dispatched
        )
        && !process_active(task).unwrap_or(true)
}

/// A completed child can leave descendants flushing output. Keep the job and
/// its locks until the group drains. On timeout, normal dispatch checks still
/// fence the worktree and all shared resources.
pub(super) async fn drain(group: &LaunchedGroup, grace: Duration) -> Result<bool> {
    wait_for_exit(grace, || group.has_live_members()).await
}

async fn wait_for_exit(grace: Duration, mut live: impl FnMut() -> Result<bool>) -> Result<bool> {
    let deadline = tokio::time::Instant::now() + grace;
    loop {
        let observation = live();
        match &observation {
            Ok(false) => return Ok(true),
            Ok(true) => {}
            // Linux can deny access to environ while an exiting descendant
            // still has a live pidfd. Keep the claim through this uncertainty.
            Err(MaccError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::PermissionDenied => {}
            Err(_) => return observation,
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return observation.map(|_| false);
        }
        tokio::time::sleep_until(deadline.min(now + Duration::from_millis(100))).await;
    }
}

/// Recheck at dispatch, including groups from a previous coordinator process.
/// A terminal result can precede both group exit and session release.
pub(crate) fn ensure_available(
    root: &Path,
    registry: &TaskRegistry,
    candidate: &Task,
) -> Result<()> {
    if let Some((name, lock)) = registry.conflicting_locks(candidate).next() {
        return Err(MaccError::Validation(format!(
            "{RESOURCE_WAIT} task {} awaits {}",
            candidate.id,
            lock.describe(name)
        )));
    }
    if crate::session_store::checkpoints::task_busy(root, &candidate.id)? {
        return Err(MaccError::Validation(format!(
            "{RESOURCE_WAIT} task {} awaits worktree (checkpoint capture in progress)",
            candidate.id
        )));
    }
    // A task ID can survive a reassignment. Never treat a different
    // claim's reservation as our own just because the ID still matches.
    for name in &candidate.exclusive_resources {
        if let Some(lock) = registry.resource_locks.get(name) {
            if lock.task_id == candidate.id && !lock.matches_assignment(candidate) {
                return Err(MaccError::Validation(format!(
                    "{RESOURCE_WAIT} task {} awaits {name} (assignment changed)",
                    candidate.id
                )));
            }
        }
    }
    use crate::session_store::occupancy::{self, Occupancy};
    for owner in &registry.tasks {
        let Some(path) = owner.worktree_path() else {
            continue;
        };
        let same = candidate.id == owner.id;
        let shared = owner
            .exclusive_resources
            .iter()
            .find(|r| !r.is_empty() && candidate.exclusive_resources.contains(r));
        let same_checkout = candidate.worktree_path().is_some_and(|candidate_path| {
            candidate_path == path
                || super::worktree_roles::same_path(Path::new(candidate_path), Path::new(path))
        });
        if !same && !same_checkout && shared.is_none() {
            continue;
        }
        let reason = if !same && owner.is_active() {
            "active claim"
        } else if process_active(owner).or_else(|error| match error {
            MaccError::Io { source, .. }
                if source.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                Ok(true)
            }
            other => Err(other),
        })? {
            "performer group active or still draining"
        } else {
            // Historical assignments keep their paths for evidence. A path
            // collision always fences files, never transfers resource ownership.
            let Some(occupied) = occupancy::inspect(root, path, registry)? else {
                continue;
            };
            if !same_checkout && !same && !occupied.holds_resources_for(&owner.id) {
                continue;
            }
            let detail = match occupied {
                Occupancy::Capture => "checkpoint capture in progress".to_owned(),
                Occupancy::Session { task, generation } => {
                    format!("session lease for {task}, generation {generation}")
                }
                Occupancy::Unverified => "unverified session lease owner".to_owned(),
            };
            return Err(MaccError::Validation(format!(
                "{RESOURCE_WAIT} task {} awaits {} on {path} ({detail})",
                candidate.id,
                if same_checkout {
                    "worktree"
                } else {
                    shared.map(String::as_str).unwrap_or("worktree")
                }
            )));
        };
        return Err(MaccError::Validation(format!(
            "{RESOURCE_WAIT} task {} awaits {} held by {} on {path} ({reason})",
            candidate.id,
            shared.map(String::as_str).unwrap_or("worktree"),
            owner.id
        )));
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::coordinator::runtime::Scope;
    use std::{
        io::{Read, Write},
        os::unix::process::CommandExt,
        process::{Command, Stdio},
    };

    #[tokio::test]
    async fn drain_rechecks_denied_access_but_never_treats_it_as_exit() {
        let denied = || MaccError::Io {
            path: "/proc/123/environ".into(),
            action: "verify managed process generation".into(),
            source: std::io::ErrorKind::PermissionDenied.into(),
        };
        let mut observations = [Err(denied()), Ok(true), Ok(false)].into_iter();
        assert!(
            wait_for_exit(Duration::from_secs(3), || observations.next().unwrap())
                .await
                .unwrap()
        );
        assert!(observations.next().is_none());
        assert!(matches!(
            wait_for_exit(Duration::ZERO, || Err(denied())).await,
            Err(MaccError::Io { source, .. }) if source.kind() == std::io::ErrorKind::PermissionDenied
        ));
    }

    #[tokio::test]
    async fn drain_waits_for_a_descendant_after_launcher_exit() {
        let generation = uuid::Uuid::new_v4();
        let scope = Scope::PerformerGroup;
        let mut launcher = Command::new("sh")
            .args(["-c", "exec 3<&0; cat <&3 &", "launcher"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .env(scope.env(), generation.to_string())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut input = launcher.stdin.take().unwrap();
        let group = LaunchedGroup::from_child(launcher.id() as i32, generation, scope);
        assert!(launcher.wait().unwrap().success());
        // The shell can exit before cat has exec'd. Prove the descendant is
        // serving the pipe before asserting that it keeps the claim alive.
        input.write_all(b"x").unwrap();
        let mut echo = [0];
        launcher
            .stdout
            .take()
            .unwrap()
            .read_exact(&mut echo)
            .unwrap();
        assert_eq!(&echo, b"x");
        assert!(!drain(&group, Duration::ZERO).await.unwrap());
        drop(input);
        assert!(drain(&group, Duration::from_secs(3)).await.unwrap());
    }
}
