use crate::{Error, Result};
use serde::Serialize;
use std::{
    io,
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

static GENERATION: AtomicUsize = AtomicUsize::new(0);
static HANDLER: OnceLock<std::result::Result<(), String>> = OnceLock::new();
thread_local! { static CURRENT: std::cell::Cell<Option<Cancellation>> = const { std::cell::Cell::new(None) }; }
#[derive(Clone, Copy)]
pub struct Cancellation(usize);
impl Cancellation {
    pub fn new() -> Result<Self> {
        let token = Self(GENERATION.load(Ordering::SeqCst));
        HANDLER
            .get_or_init(|| {
                ctrlc::set_handler(|| {
                    GENERATION.fetch_add(1, Ordering::SeqCst);
                })
                .map_err(|e| e.to_string())
            })
            .as_ref()
            .map_err(|e| Error::Operational(format!("Cannot install Ctrl-C handler: {e}")))?;
        Ok(token)
    }
    pub fn cancelled(self) -> bool {
        self.0 != GENERATION.load(Ordering::SeqCst)
    }
}
pub fn with_cancellation<T>(token: Cancellation, run: impl FnOnce() -> T) -> T {
    struct Reset(Option<Cancellation>);
    impl Drop for Reset {
        fn drop(&mut self) {
            CURRENT.set(self.0);
        }
    }
    let _reset = Reset(CURRENT.replace(Some(token)));
    run()
}
/// The enclosing operation's token, or a new one if none is in scope. Use this
/// at operation entry points so an outer scope (the CLI) keeps ownership of
/// signals that arrived before the operation started.
pub fn current_or_new() -> Result<Cancellation> {
    match CURRENT.get() {
        Some(t) => Ok(t),
        None => Cancellation::new(),
    }
}
pub fn cancelled() -> bool {
    CURRENT.get().is_some_and(Cancellation::cancelled)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Exited(i32),
    TimedOut,
    Cancelled,
}
impl Outcome {
    pub fn code(self) -> i32 {
        match self {
            Self::Exited(code) => code,
            Self::TimedOut => 124,
            Self::Cancelled => 130,
        }
    }
    pub fn interruption(self) -> Option<&'static str> {
        match self {
            Self::Exited(_) => None,
            Self::TimedOut => Some("timed_out"),
            Self::Cancelled => Some("interrupted"),
        }
    }
}

pub struct Managed {
    child: Child,
    group: platform::Group,
    active: bool,
    started: Instant,
    cancellation: Option<Cancellation>,
}
impl Managed {
    fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }
    /// Each pipe can be taken once and only if it was configured as
    /// `Stdio::piped()`; otherwise a controlled error instead of a panic.
    pub fn stdout(&mut self) -> Result<ChildStdout> {
        self.child_mut()
            .stdout
            .take()
            .ok_or_else(|| missing_pipe("stdout"))
    }
    pub fn stderr(&mut self) -> Result<ChildStderr> {
        self.child_mut()
            .stderr
            .take()
            .ok_or_else(|| missing_pipe("stderr"))
    }
    pub fn stdin(&mut self) -> Result<ChildStdin> {
        self.child_mut()
            .stdin
            .take()
            .ok_or_else(|| missing_pipe("stdin"))
    }
    pub fn spawn(cmd: &mut Command) -> Result<Self> {
        Self::spawn_with(cmd, current_or_new()?)
    }
    pub fn spawn_with(cmd: &mut Command, token: Cancellation) -> Result<Self> {
        Self::spawn_inner(cmd, Some(token))
    }
    pub(crate) fn spawn_git(cmd: &mut Command) -> Result<Self> {
        Cancellation::new()?;
        Self::spawn_inner(cmd, None)
    }
    fn spawn_inner(cmd: &mut Command, cancellation: Option<Cancellation>) -> Result<Self> {
        if cancellation.is_some_and(Cancellation::cancelled) {
            return Err(interrupted_before_start());
        }
        let group =
            platform::Group::prepare(cmd).map_err(|e| Error::io("preparing process group", e))?;
        let mut child = cmd
            .spawn()
            .map_err(|e| spawn_error(cmd, cancellation.is_none(), e))?;
        let group = match group.attach(&child) {
            Ok(g) => g,
            Err(e) => {
                if let Err(cleanup) = terminate(&mut child, Child::kill) {
                    return Err(Error::io(
                        "attaching process group; workspace retained",
                        combined(e, cleanup),
                    ));
                }
                return Err(Error::io("attaching process group; workspace retained", e));
            }
        };
        Ok(Self {
            child,
            group,
            active: true,
            started: Instant::now(),
            cancellation,
        })
    }
    pub fn wait(self, limit: Option<Duration>) -> Result<Outcome> {
        self.wait_inner(limit, false)
    }

    /// Guard reports shell-style signal codes; other callers require a real exit code.
    pub(crate) fn wait_guard(self, limit: Option<Duration>) -> Result<Outcome> {
        self.wait_inner(limit, true)
    }

    fn wait_inner(mut self, limit: Option<Duration>, shell_status: bool) -> Result<Outcome> {
        drop(self.child.stdin.take());
        let result = self.poll(limit, shell_status);
        if let Err(e) = self.cleanup() {
            let error = match result {
                Err(wait) => combined(wait, e),
                Ok(_) => e,
            };
            return Err(Error::io(
                "stopping process group; workspace retained",
                error,
            ));
        }
        result.map_err(|e| Error::io("waiting for command", e))
    }
    fn poll(&mut self, limit: Option<Duration>, _shell_status: bool) -> io::Result<Outcome> {
        let mut delay = Duration::from_micros(250);
        loop {
            let exited = self.child.try_wait()?;
            // Deadline wins: elapsed is sampled *after* observing the exit, so
            // an exit is accepted only when observed strictly before the limit.
            if deadline_passed(self.started.elapsed(), limit) {
                return Ok(Outcome::TimedOut);
            }
            if let Some(status) = exited {
                #[cfg(unix)]
                if _shell_status {
                    use std::os::unix::process::ExitStatusExt;
                    if let Some(signal) = status.signal() {
                        return Ok(Outcome::Exited(128 + signal));
                    }
                }
                return status.code().map(Outcome::Exited).ok_or_else(|| {
                    io::Error::other(format!("command terminated without exit code: {status}"))
                });
            }
            if self.cancellation.is_some_and(Cancellation::cancelled) {
                return Ok(Outcome::Cancelled);
            }
            thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_millis(20));
        }
    }
    fn cleanup(&mut self) -> io::Result<()> {
        self.active = false;
        if let Err(group) = self.group.stop() {
            return match terminate(&mut self.child, Child::kill) {
                Ok(()) => Err(group),
                Err(e) => Err(combined(group, e)),
            };
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        reap(&mut self.child, deadline)?;
        #[cfg(unix)]
        while !self.group.empty()? {
            pause(deadline)?;
        }
        Ok(())
    }
}
impl Drop for Managed {
    fn drop(&mut self) {
        if self.active {
            let _ = self.cleanup();
        }
    }
}
fn deadline_passed(elapsed: Duration, limit: Option<Duration>) -> bool {
    limit.is_some_and(|d| elapsed >= d)
}
fn missing_pipe(name: &str) -> Error {
    Error::Operational(format!("{name} is not piped or was already taken"))
}
/// Pre-spawn cancellation is an `Operational` error, like a failed Ctrl-C
/// handler install; after spawn the same condition is `Outcome::Cancelled`.
/// A token that reads as already cancelled, as if Ctrl-C arrived before it.
#[cfg(test)]
pub(crate) fn already_cancelled() -> Cancellation {
    Cancellation(GENERATION.load(Ordering::SeqCst).wrapping_sub(1))
}

fn interrupted_before_start() -> Error {
    Error::Operational("interrupted before command start".into())
}
/// `NotFound` from spawn is ambiguous: the program or the working directory
/// may be missing. Only blame Git when the cwd (if set) exists.
fn spawn_error(cmd: &Command, git: bool, e: io::Error) -> Error {
    if let Some(dir) = cmd.get_current_dir().filter(|d| !d.is_dir()) {
        return Error::io(
            format!(
                "starting command: working directory {} unavailable",
                dir.display()
            ),
            e,
        );
    }
    if git && e.kind() == io::ErrorKind::NotFound {
        Error::GitMissing
    } else {
        Error::io("starting command", e)
    }
}
fn combined(error: io::Error, cleanup: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{error}; cleanup failed: {cleanup}"))
}
fn pause(deadline: Instant) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "process termination not confirmed",
        ));
    }
    thread::sleep(Duration::from_millis(5));
    Ok(())
}
fn reap(child: &mut Child, deadline: Instant) -> io::Result<()> {
    while child.try_wait()?.is_none() {
        pause(deadline)?;
    }
    Ok(())
}
fn terminate(child: &mut Child, kill: impl FnOnce(&mut Child) -> io::Result<()>) -> io::Result<()> {
    if child.try_wait()?.is_none() {
        kill(child)?;
        reap(child, Instant::now() + Duration::from_secs(2))?;
    }
    Ok(())
}

#[cfg(unix)]
#[path = "process/unix.rs"]
mod platform;

#[cfg(windows)]
#[path = "process/windows.rs"]
mod platform;

#[cfg(test)]
mod lifecycle_tests;
