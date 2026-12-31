//! Bind stop requests to a launcher-created process group and generation.
use crate::{MaccError, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Scope {
    CoordinatorSession,
    PerformerGroup,
}

impl Scope {
    pub fn env(self) -> &'static str {
        match self {
            Self::CoordinatorSession => "MACC_COORDINATOR_GENERATION",
            Self::PerformerGroup => "MACC_PERFORMER_GENERATION",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LaunchedGroup {
    pub leader: i32,
    pub generation: Uuid,
    pub leader_identity: Option<String>,
    pub scope: Scope,
}

impl LaunchedGroup {
    /// Ask only the original launcher to run its exit trap. Pin the process
    /// before checking its identity so PID reuse cannot redirect the signal.
    #[cfg(target_os = "linux")]
    pub(crate) fn terminate_leader(&self) -> Result<()> {
        if let Some(target) = linux::Target::open(self.leader)? {
            if linux::leader_matches(self)? {
                target.send(self, libc::SIGTERM)?;
            }
        }
        Ok(())
    }

    /// The launcher has been reaped. Never target its numeric PID again,
    /// or signal an entire group that may now have a different owner.
    #[cfg(target_os = "linux")]
    pub(crate) fn kill_remaining_members(&self) -> Result<()> {
        for member in linux::members(self)? {
            if member.pid != self.leader {
                member.send(self, libc::SIGKILL)?;
            }
        }
        Ok(())
    }

    pub fn from_child(leader: i32, generation: Uuid, scope: Scope) -> Self {
        Self {
            leader,
            generation,
            scope,
            leader_identity: super::process_identity(leader.into()),
        }
    }

    pub fn is_running(&self) -> Result<bool> {
        #[cfg(target_os = "linux")]
        {
            linux::leader_matches(self)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(self.leader_identity.is_some()
                && self.leader_identity == super::process_identity(self.leader.into()))
        }
    }

    /// A live process identity alone cannot attest which assignment was launched.
    /// Check all markers in the same environment snapshot while pinning the leader.
    #[cfg(target_os = "linux")]
    pub(crate) fn matches_launch(&self, markers: &[String]) -> Result<bool> {
        if self.leader <= 1 || self.generation.is_nil() {
            return Ok(false);
        }
        let Some(target) = linux::Target::open(self.leader)? else {
            return Ok(false);
        };
        let generation = format!("{}={}", self.scope.env(), self.generation);
        Ok(self.is_running()?
            && target.has_markers(std::iter::once(&generation).chain(markers))?
            && target.alive()?)
    }

    /// The launcher may have exited while its provider is still draining.
    pub(crate) fn has_live_members(&self) -> Result<bool> {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: signal zero only checks whether the group exists. Avoid
            // walking /proc for historical registrations that are already gone.
            if self.leader > 1
                && unsafe { libc::killpg(self.leader, 0) } < 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return Ok(false);
            }
            Ok(!linux::members(self)?.is_empty())
        }
        #[cfg(not(target_os = "linux"))]
        self.is_running()
    }

    pub fn stop(&self, graceful: bool, grace: std::time::Duration) -> Result<usize> {
        #[cfg(target_os = "linux")]
        {
            let members = linux::members(self)?;
            let mut sent = Vec::new();
            for member in members {
                if member.send(self, libc::SIGTERM)? {
                    sent.push(member);
                }
            }
            let mut signaled: std::collections::HashSet<_> = sent.iter().map(|p| p.pid).collect();
            if !graceful && !sent.is_empty() {
                let start = std::time::Instant::now();
                while start.elapsed() < grace {
                    let mut alive = false;
                    for target in &sent {
                        alive |= target.send(self, 0)?;
                    }
                    if !alive {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(40));
                }
                for member in sent {
                    member.send(self, libc::SIGKILL)?;
                }
                // Include children spawned during graceful shutdown.
                for member in linux::members(self)? {
                    if member.send(self, libc::SIGKILL)? {
                        signaled.insert(member.pid);
                    }
                }
            }
            Ok(signaled.len())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (graceful, grace);
            Err(MaccError::Validation(
                "Verified process signalling requires Linux pidfd support".into(),
            ))
        }
    }
}

/// A read-only process snapshot. A PID in an old registry can still be
/// inspected, but a recorded launch identity must never be ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessObservation {
    Live { pgid: i64 },
    Exited,
    Unknown,
}

pub(crate) fn observe_performer(pid: i64, group: Option<&LaunchedGroup>) -> ProcessObservation {
    let Some(pid) = i32::try_from(pid).ok().filter(|pid| *pid > 0) else {
        return ProcessObservation::Unknown;
    };
    #[cfg(target_os = "linux")]
    {
        linux::observe(pid, group).unwrap_or(ProcessObservation::Unknown)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let Some(identity) = super::process_identity(pid.into()) else {
            return ProcessObservation::Unknown;
        };
        if group.is_some_and(|g| {
            g.scope != Scope::PerformerGroup
                || g.leader != pid
                || g.leader_identity.as_ref() != Some(&identity)
        }) {
            return ProcessObservation::Unknown;
        }
        // SAFETY: getpgid only reads kernel state for a positive PID.
        let pgid = unsafe { libc::getpgid(pid) };
        if pgid > 0 && super::process_identity(pid.into()) == Some(identity) {
            ProcessObservation::Live { pgid: pgid.into() }
        } else {
            ProcessObservation::Unknown
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, group);
        ProcessObservation::Unknown
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::{
        fs, io,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
    };

    fn gone(e: &io::Error) -> bool {
        matches!(e.raw_os_error(), Some(libc::ESRCH | libc::ENOENT))
    }

    pub(super) fn observe(pid: i32, group: Option<&LaunchedGroup>) -> Result<ProcessObservation> {
        use ProcessObservation::*;
        let Some(target) = Target::open(pid)? else {
            return Ok(Exited);
        };
        // Verify the same process is still alive after reading its group.
        // A zombie or a reused numeric PID cannot supply a PGID.
        let matches = match group {
            None => true,
            Some(g) if g.scope != Scope::PerformerGroup || g.generation.is_nil() => false,
            Some(g) if pid == g.leader => leader_matches(g)?,
            Some(g) => {
                target.has_marker(format!("{}={}", g.scope.env(), g.generation).as_bytes())?
            }
        };
        // SAFETY: getpgid reads kernel state without sending a signal.
        let pgid = unsafe { libc::getpgid(pid) };
        if !target.alive()? {
            return Ok(Exited);
        }
        if !matches || pgid <= 0 || group.is_some_and(|g| pgid != g.leader) {
            return Ok(Unknown);
        }
        Ok(Live { pgid: pgid.into() })
    }

    fn error(e: io::Error) -> MaccError {
        MaccError::Io {
            path: "/proc".into(),
            action: "verify or signal managed process".into(),
            source: e,
        }
    }

    fn member(group: &LaunchedGroup, pid: i32) -> bool {
        // SAFETY: both calls only inspect kernel membership for a positive PID.
        (unsafe {
            match group.scope {
                Scope::CoordinatorSession => libc::getsid(pid),
                Scope::PerformerGroup => libc::getpgid(pid),
            }
        }) == group.leader
    }

    pub(super) struct Target {
        pub(super) pid: i32,
        fd: OwnedFd,
    }

    impl Target {
        pub(super) fn open(pid: i32) -> Result<Option<Self>> {
            // SAFETY: pidfd_open takes a positive PID and zero flags.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
            if fd < 0 {
                let e = io::Error::last_os_error();
                return if gone(&e) { Ok(None) } else { Err(error(e)) };
            }
            // SAFETY: the kernel returned a new owned descriptor.
            let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            Ok(Some(Self { pid, fd }))
        }

        pub(super) fn alive(&self) -> Result<bool> {
            self.alive_after(0)
        }

        fn alive_after(&self, timeout_ms: i32) -> Result<bool> {
            // An exited child can remain in /proc until its parent reaps it.
            let mut state = libc::pollfd {
                fd: self.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll receives one initialized descriptor and a bounded timeout.
            match unsafe { libc::poll(&mut state, 1, timeout_ms) } {
                0 => Ok(true),
                -1 => Err(error(io::Error::last_os_error())),
                _ => Ok(false),
            }
        }

        fn has_marker(&self, marker: &[u8]) -> Result<bool> {
            let path = format!("/proc/{}/environ", self.pid);
            self.verify_marker(marker, || fs::read(&path))
        }

        pub(super) fn has_markers<'a>(
            &self,
            markers: impl Iterator<Item = &'a String> + Clone,
        ) -> Result<bool> {
            let path = format!("/proc/{}/environ", self.pid);
            self.verify_environment(
                |env| markers.clone().all(|m| contains(env, m.as_bytes())),
                || fs::read(&path),
            )
        }

        fn verify_marker(
            &self,
            marker: &[u8],
            read: impl FnMut() -> io::Result<Vec<u8>>,
        ) -> Result<bool> {
            self.verify_environment(|env| contains(env, marker), read)
        }

        fn verify_environment(
            &self,
            matches: impl Fn(&[u8]) -> bool,
            mut read: impl FnMut() -> io::Result<Vec<u8>>,
        ) -> Result<bool> {
            // exec can replace the address space between reads of environ,
            // leaving an empty or truncated first snapshot. Exit can also
            // deny access just before the pidfd becomes readable.
            let first = read();
            let wait_ms = match &first {
                Ok(env) if matches(env) => return Ok(true),
                Ok(env) if env.is_empty() => Some(10),
                Ok(_) => Some(0), // Reopen a possible short read without delaying unrelated processes.
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Some(10),
                _ => None,
            };
            let result = if let Some(timeout) = wait_ms {
                if !self.alive_after(timeout)? {
                    return Ok(false);
                }
                read()
            } else {
                first
            };
            match result {
                Ok(env) => Ok(matches(&env)),
                Err(e) if gone(&e) || !self.alive()? => Ok(false),
                Err(source) => Err(MaccError::Io {
                    path: format!("/proc/{}/environ", self.pid),
                    action: "verify managed process generation".into(),
                    source,
                }),
            }
        }

        pub(super) fn send(&self, group: &LaunchedGroup, sig: i32) -> Result<bool> {
            if !member(group, self.pid) {
                return Ok(false);
            }
            if !self.alive()? {
                return Ok(false);
            }
            // SAFETY: this descriptor pins the process authenticated at discovery.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.fd.as_raw_fd(),
                    sig,
                    std::ptr::null::<libc::siginfo_t>(),
                    0u32,
                )
            };
            if rc == 0 {
                return Ok(true);
            }
            let e = io::Error::last_os_error();
            if gone(&e) {
                Ok(false)
            } else {
                Err(MaccError::Io {
                    path: format!("/proc/{}", self.pid),
                    action: format!("send signal {sig} to verified process"),
                    source: e,
                })
            }
        }
    }

    fn contains(env: &[u8], marker: &[u8]) -> bool {
        env.split_inclusive(|b| *b == 0)
            .any(|entry| entry.strip_suffix(&[0]) == Some(marker))
    }

    pub(super) fn leader_matches(group: &LaunchedGroup) -> Result<bool> {
        if group.leader <= 1 || !member(group, group.leader) {
            return Ok(false);
        }
        if let Some(expected) = &group.leader_identity {
            return Ok(
                super::super::process_identity(group.leader.into()).as_ref() == Some(expected)
            );
        }
        let Some(target) = Target::open(group.leader)? else {
            return Ok(false);
        };
        target.has_marker(format!("{}={}", group.scope.env(), group.generation).as_bytes())
    }

    pub(super) fn members(group: &LaunchedGroup) -> Result<Vec<Target>> {
        if group.leader <= 1 || group.generation.is_nil() {
            return Err(MaccError::Validation(
                "Invalid managed process registration".into(),
            ));
        }
        let marker = format!("{}={}", group.scope.env(), group.generation);
        let mut targets = Vec::new();
        for entry in fs::read_dir("/proc").map_err(error)? {
            let entry = entry.map_err(error)?;
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<i32>().ok())
            else {
                continue;
            };
            if !member(group, pid) {
                continue;
            }
            let Some(target) = Target::open(pid)? else {
                continue;
            };
            if !member(group, pid) {
                continue;
            }
            // Only a private session guarantees every member descends from the
            // launcher. A worker group can share the invoking shell's session.
            if !target.alive()? {
                continue;
            }
            let leader = leader_matches(group)?;
            if !leader && super::super::process_identity(group.leader.into()).is_some() {
                continue;
            }
            if (leader && (group.scope == Scope::CoordinatorSession || pid == group.leader))
                || target.has_marker(marker.as_bytes())?
            {
                targets.push(target);
            }
        }
        Ok(targets)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn transient_environment_requires_a_matching_generation_on_retry() {
            let target = Target::open(std::process::id() as i32).unwrap().unwrap();
            let marker = b"GEN=test";
            for first in [
                Ok(vec![]),
                Ok(b"OTHER=a\0GE".to_vec()),
                Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            ] {
                let mut reads = [first, Ok(b"OTHER=a\0GEN=test\0".to_vec())].into_iter();
                assert!(target
                    .verify_marker(marker, || reads.next().unwrap())
                    .unwrap());
            }
            let mut reads = [Ok(b"GEN=test".to_vec()), Ok(b"GEN=other\0".to_vec())].into_iter();
            assert!(!target
                .verify_marker(marker, || reads.next().unwrap())
                .unwrap());
        }

        #[test]
        fn persistent_denial_on_a_live_process_fails_closed() {
            let target = Target::open(std::process::id() as i32).unwrap().unwrap();
            let err = target
                .verify_marker(b"GEN=test", || Err(io::ErrorKind::PermissionDenied.into()))
                .unwrap_err();
            assert!(matches!(err, MaccError::Io {path, source, ..}
                if path == format!("/proc/{}/environ", target.pid) && source.kind() == io::ErrorKind::PermissionDenied));
        }

        #[test]
        fn denied_environment_during_exit_is_resolved_by_the_pinned_pidfd() {
            let mut child = std::process::Command::new("true").spawn().unwrap();
            let target = Target::open(child.id() as i32).unwrap().unwrap();
            child.wait().unwrap();
            assert!(!target
                .verify_marker(b"GEN=test", || Err(io::ErrorKind::PermissionDenied.into()))
                .unwrap());
        }
    }
}
