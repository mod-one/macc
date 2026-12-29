//! Own the launcher until reaped. Pipe lifetime is independent of process
//! lifetime, so a detached writer must never hold a phase job open.
use std::{
    cell::Cell,
    io::{self, Read},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
use crate::coordinator::runtime::{LaunchedGroup, Scope};

const POLL: Duration = Duration::from_millis(10);
const EXIT_DRAIN: Duration = Duration::from_secs(2);
const CANCEL_DRAIN: Duration = Duration::from_millis(200);
const GRACE: Duration = Duration::from_secs(crate::coordinator::runtime::FORCE_KILL_GRACE_SECONDS);

pub(super) struct Captured {
    pub output: Output,
    pub incomplete: bool,
}

struct Stream {
    #[cfg(unix)]
    reader: io::PipeReader,
    #[cfg(not(unix))]
    reader: tempfile::NamedTempFile,
    bytes: Vec<u8>,
    closed: bool,
}

impl Stream {
    fn open() -> io::Result<(Self, Stdio)> {
        #[cfg(unix)]
        let (reader, writer) = {
            use std::os::fd::AsRawFd;
            let (reader, writer) = io::pipe()?;
            let fd = reader.as_raw_fd();
            // SAFETY: reader owns this descriptor throughout both calls.
            // Only the read end changes. Providers still get blocking writes.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                return Err(io::Error::last_os_error());
            }
            (reader, writer)
        };
        #[cfg(not(unix))]
        let (reader, writer) = {
            // A synchronous pipe read cannot be cancelled portably. Use a
            // private spool with an independent file offset for the writer.
            let reader = tempfile::NamedTempFile::new()?;
            let writer = reader.reopen()?;
            (reader, writer)
        };
        Ok((
            Self {
                reader,
                bytes: Vec::new(),
                closed: false,
            },
            writer.into(),
        ))
    }

    /// Bound each turn even when a writer continuously refills the pipe.
    #[cfg(unix)]
    fn drain(&mut self, _exited: bool) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        let mut buf = [0; 16384];
        for _ in 0..16 {
            match self.reader.read(&mut buf) {
                Ok(0) => {
                    self.closed = true;
                    break;
                }
                Ok(n) => self.bytes.extend_from_slice(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    break
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn drain(&mut self, exited: bool) -> io::Result<()> {
        if exited && !self.closed {
            let file = self.reader.as_file_mut();
            let len = file.metadata()?.len();
            file.take(len).read_to_end(&mut self.bytes)?;
            self.closed = true;
        }
        Ok(())
    }
}

pub(super) fn phase_output(
    attempts_started: &Cell<usize>,
    command: &mut Command,
    cancelled: Option<&AtomicBool>,
    mut heartbeat: impl FnMut(),
) -> io::Result<Captured> {
    let (mut out, stdout) = Stream::open()?;
    let (mut err, stderr) = Stream::open()?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(target_os = "linux")]
    let generation = uuid::Uuid::new_v4();
    #[cfg(target_os = "linux")]
    command.env(Scope::PerformerGroup.env(), generation.to_string());
    let spawned = command
        .stdout(stdout)
        .stderr(stderr)
        .stdin(Stdio::null())
        .spawn();
    // Command retains its own copies of explicit writers across spawn.
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = spawned?;
    #[cfg(target_os = "linux")]
    let group = LaunchedGroup::from_child(child.id() as i32, generation, Scope::PerformerGroup);
    attempts_started.set(attempts_started.get() + 1);
    heartbeat();
    let mut last_beat = Instant::now();
    let mut cancelling = None;
    let mut exit = None;
    let mut cleaned = false;
    loop {
        if exit.is_none() {
            if let Some(status) = child.try_wait()? {
                exit = Some((status, Instant::now()));
            }
        }
        if cancelling.is_none() && cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            cancelling = Some(Instant::now());
            if exit.is_none() {
                // Give the runner's EXIT trap time to finalize the session.
                #[cfg(target_os = "linux")]
                if let Err(error) = group.terminate_leader() {
                    tracing::warn!(%error, "Cannot verify phase launcher for graceful shutdown");
                }
                #[cfg(all(unix, not(target_os = "linux")))]
                // SAFETY: we exclusively own this unreaped direct child.
                unsafe {
                    libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
                }
                #[cfg(not(unix))]
                child.kill()?;
            }
        }
        if exit.is_none() && cancelling.is_some_and(|at| at.elapsed() >= GRACE) {
            child.kill()?;
            exit = Some((child.wait()?, Instant::now()));
        }
        if exit.is_some() && cancelling.is_some() && !cleaned {
            cleaned = true;
            #[cfg(target_os = "linux")]
            if let Err(error) = group.kill_remaining_members() {
                tracing::warn!(%error, "Cannot verify remaining phase processes");
            }
        }

        let before = (out.bytes.len(), err.bytes.len());
        if let Err(error) = out
            .drain(exit.is_some())
            .and_then(|()| err.drain(exit.is_some()))
        {
            if exit.is_none() {
                let _ = child.kill();
                let _ = child.wait();
                #[cfg(target_os = "linux")]
                let _ = group.kill_remaining_members();
            }
            return Err(error);
        }
        if let Some((status, exited)) = exit {
            let incomplete = !out.closed || !err.closed;
            let timeout = if cancelling.is_some() {
                CANCEL_DRAIN
            } else {
                EXIT_DRAIN
            };
            if !incomplete || exited.elapsed() >= timeout {
                if incomplete {
                    tracing::warn!(
                        stdout_bytes = out.bytes.len(),
                        stderr_bytes = err.bytes.len(),
                        "Phase output drain expired after launcher exit"
                    );
                }
                return Ok(Captured {
                    output: Output {
                        status,
                        stdout: out.bytes,
                        stderr: err.bytes,
                    },
                    incomplete,
                });
            }
        } else if last_beat.elapsed() >= Duration::from_secs(2) {
            heartbeat();
            last_beat = Instant::now();
        }
        if before == (out.bytes.len(), err.bytes.len()) {
            std::thread::sleep(POLL);
        }
    }
}

#[cfg(all(test, unix))]
mod cancellation_tests;
