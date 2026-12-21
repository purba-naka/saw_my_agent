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
mod platform {
    use super::*;
    use std::os::unix::process::CommandExt;
    pub struct Group(i32);
    impl Group {
        pub fn prepare(cmd: &mut Command) -> io::Result<Self> {
            cmd.process_group(0);
            Ok(Self(0))
        }
        pub fn attach(self, child: &Child) -> io::Result<Self> {
            Ok(Self(child.id() as i32))
        }
        pub fn empty(&self) -> io::Result<bool> {
            if unsafe { libc::kill(-self.0, 0) } == 0 {
                return Ok(only_zombies(self.0));
            }
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ESRCH) {
                Ok(true)
            } else {
                Err(e)
            }
        }
        pub fn stop(&self) -> io::Result<()> {
            if unsafe { libc::kill(-self.0, libc::SIGKILL) } == 0 {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ESRCH) {
                Ok(())
            } else {
                Err(e)
            }
        }
    }

    /// Orphaned descendants are reparented to PID 1; when that is not a
    /// reaping init (e.g. Docker without `--init`) they stay zombies forever
    /// and keep `kill(-pgid, 0)` succeeding. Zombies cannot run or write, so
    /// they do not count as live. Any doubt (no /proc) means "still live".
    #[cfg(target_os = "linux")]
    fn only_zombies(pgid: i32) -> bool {
        let Ok(rd) = std::fs::read_dir("/proc") else {
            return false;
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            if !name
                .to_str()
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
            {
                continue;
            }
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            // Fields after the parenthesised comm: state ppid pgrp ...
            let Some((_, rest)) = stat.rsplit_once(')') else {
                return false;
            };
            let mut f = rest.split_whitespace();
            let (Some(state), _, Some(pgrp)) = (f.next(), f.next(), f.next()) else {
                return false;
            };
            if pgrp.parse() == Ok(pgid) && !matches!(state, "Z" | "X") {
                return false;
            }
        }
        true
    }
    #[cfg(not(target_os = "linux"))]
    fn only_zombies(_pgid: i32) -> bool {
        false
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        mem::{size_of, zeroed},
        os::windows::{
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
            process::CommandExt,
        },
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_NO_MORE_ITEMS, HANDLE},
        System::{
            Diagnostics::ProcessSnapshotting::*,
            JobObjects::*,
            Threading::{
                CREATE_SUSPENDED, GetCurrentProcess, GetProcessIdOfThread, OpenThread,
                ResumeThread, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
            },
        },
    };

    struct Snapshot(HPSS);
    impl Drop for Snapshot {
        fn drop(&mut self) {
            unsafe { PssFreeSnapshot(GetCurrentProcess(), self.0) };
        }
    }
    struct Marker(HPSSWALK);
    impl Drop for Marker {
        fn drop(&mut self) {
            unsafe { PssWalkMarkerFree(self.0) };
        }
    }
    fn check(status: u32) -> io::Result<()> {
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }
    fn suspended_thread(child: &Child) -> io::Result<OwnedHandle> {
        let mut snapshot = null_mut();
        check(unsafe {
            PssCaptureSnapshot(child.as_raw_handle(), PSS_CAPTURE_THREADS, 0, &mut snapshot)
        })?;
        let snapshot = Snapshot(snapshot);
        let mut marker = null_mut();
        check(unsafe { PssWalkMarkerCreate(null(), &mut marker) })?;
        let marker = Marker(marker);
        let next = |entry: &mut PSS_THREAD_ENTRY| unsafe {
            PssWalkSnapshot(
                snapshot.0,
                PSS_WALK_THREADS,
                marker.0,
                (entry as *mut PSS_THREAD_ENTRY).cast(),
                size_of::<PSS_THREAD_ENTRY>() as u32,
            )
        };
        let mut entry = PSS_THREAD_ENTRY::default();
        check(next(&mut entry))?;
        if next(&mut PSS_THREAD_ENTRY::default()) != ERROR_NO_MORE_ITEMS {
            return Err(io::Error::other("expected exactly one initial thread"));
        }
        let handle = unsafe {
            OpenThread(
                THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                0,
                entry.ThreadId,
            )
        };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let thread = unsafe { OwnedHandle::from_raw_handle(handle) };
        if unsafe { GetProcessIdOfThread(handle) } != child.id() {
            return Err(io::Error::other("initial thread owner mismatch"));
        }
        Ok(thread)
    }
    pub struct Group(HANDLE);
    impl Group {
        pub fn prepare(cmd: &mut Command) -> io::Result<Self> {
            cmd.creation_flags(CREATE_SUSPENDED);
            let handle = unsafe { CreateJobObjectW(null(), null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let group = Self(handle);
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(group)
        }
        pub fn attach(self, child: &Child) -> io::Result<Self> {
            if unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let thread = suspended_thread(child)?;
            match unsafe { ResumeThread(thread.as_raw_handle()) } {
                1 => Ok(self),
                u32::MAX => Err(io::Error::last_os_error()),
                _ => Err(io::Error::other("unexpected initial thread suspend count")),
            }
        }
        pub fn stop(&self) -> io::Result<()> {
            if unsafe { TerminateJobObject(self.0, 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut interval = Duration::ZERO;
            loop {
                let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
                if unsafe {
                    QueryInformationJobObject(
                        self.0,
                        JobObjectBasicAccountingInformation,
                        (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                        size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                        std::ptr::null_mut(),
                    )
                } == 0
                {
                    return Err(io::Error::last_os_error());
                }
                if accounting.ActiveProcesses == 0 {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Job Object still has active processes",
                    ));
                }
                if !interval.is_zero() {
                    thread::sleep(interval);
                }
                interval =
                    (interval * 2 + Duration::from_micros(100)).min(Duration::from_millis(20));
            }
        }
    }
    impl Drop for Group {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows_sys::Win32::Foundation::DuplicateHandle;

        fn suspended_command(dir: &std::path::Path) -> (Group, Child) {
            let mut cmd = Command::new("cmd.exe");
            cmd.current_dir(dir)
                .args(["/D", "/C", "echo ran>marker & cmd.exe /D /C exit 0"]);
            let group = Group::prepare(&mut cmd).unwrap();
            let child = cmd.spawn().unwrap();
            (group, child)
        }

        #[test]
        fn startup_and_first_descendant_are_contained() {
            let dir = tempfile::tempdir().unwrap();
            let (group, mut child) = suspended_command(dir.path());
            thread::sleep(Duration::from_millis(150));
            let marker = dir.path().join("marker");
            let ran_early = marker.exists();
            let group = group.attach(&child).unwrap();
            assert!(child.wait().unwrap().success());
            assert!(!ran_early && marker.exists());
            let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            assert_ne!(
                unsafe {
                    QueryInformationJobObject(
                        group.0,
                        JobObjectBasicAccountingInformation,
                        (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                        size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                        null_mut(),
                    )
                },
                0
            );
            assert!(info.TotalProcesses >= 2);
        }

        #[test]
        fn denied_assignment_keeps_child_suspended() {
            let dir = tempfile::tempdir().unwrap();
            let (group, mut child) = suspended_command(dir.path());
            let mut restricted = null_mut();
            let process = unsafe { GetCurrentProcess() };
            assert_ne!(
                unsafe { DuplicateHandle(process, group.0, process, &mut restricted, 0, 0, 0) },
                0
            );
            let result = Group(restricted).attach(&child);
            thread::sleep(Duration::from_millis(150));
            let denied = terminate(&mut child, |_| Err(io::ErrorKind::PermissionDenied.into()));
            terminate(&mut child, Child::kill).unwrap();
            assert_eq!(denied.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
            assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::PermissionDenied));
            assert!(!dir.path().join("marker").exists());
        }
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn cancellation_is_shared_but_not_reset_by_new_work() {
        let current = Cancellation::new().unwrap();
        let stale = Cancellation(current.0.wrapping_sub(1));
        with_cancellation(stale, || {
            let worker = thread::spawn(move || {
                with_cancellation(
                    stale,
                    || matches!(Managed::spawn(&mut echo_command()), Err(Error::Operational(m)) if m.contains("interrupted")),
                )
            });
            with_cancellation(Cancellation::new().unwrap(), || assert!(!cancelled()));
            assert!(worker.join().unwrap());
            assert!(cancelled());
        });
        assert!(!cancelled());
    }

    #[test]
    fn real_exit_one_is_preserved() {
        let mut cmd = Command::new(if cfg!(windows) { "cmd.exe" } else { "sh" });
        cmd.current_dir(std::env::temp_dir())
            .args(if cfg!(windows) {
                ["/C", "exit 1"]
            } else {
                ["-c", "exit 1"]
            });
        assert_eq!(
            Managed::spawn(&mut cmd).unwrap().wait(None).unwrap(),
            Outcome::Exited(1)
        );
    }

    #[cfg(unix)]
    #[test]
    fn signal_is_not_exit_one() {
        let mut cmd = Command::new("sh");
        cmd.current_dir(std::env::temp_dir())
            .args(["-c", "kill -TERM $$"]);
        assert!(Managed::spawn(&mut cmd).unwrap().wait(None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn failed_kill_returns_and_timeout_reaps_before_late_write() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new("sh");
        cmd.current_dir(dir.path()).args([
            "-c",
            "while [ ! -f release ]; do :; done; echo late > marker",
        ]);
        let mut managed = Managed::spawn(&mut cmd).unwrap();
        let pid = managed.child.id() as i32;
        assert_eq!(
            terminate(&mut managed.child, |_| Err(
                io::ErrorKind::PermissionDenied.into()
            ))
            .unwrap_err()
            .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            managed.wait(Some(Duration::ZERO)).unwrap(),
            Outcome::TimedOut
        );
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        std::fs::write(dir.path().join("release"), "").unwrap();
        thread::sleep(Duration::from_millis(50));
        assert!(!dir.path().join("marker").exists());
    }

    fn echo_command() -> Command {
        let mut cmd = Command::new(if cfg!(windows) { "cmd.exe" } else { "sh" });
        if cfg!(windows) {
            cmd.args(["/C", "echo hi"]);
        } else {
            cmd.args(["-c", "echo hi"]);
        }
        cmd.current_dir(std::env::temp_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }

    /// The fast path used for frequent internal Git plumbing must stay fast:
    /// this is a regression guard for a real bug where Windows job
    /// containment enumerated every thread on the system per call,
    /// turning a ~18ms `git` spawn into ~400ms.
    #[test]
    fn fast_path_spawn_git_has_bounded_overhead() {
        let start = Instant::now();
        for _ in 0..20 {
            let managed = Managed::spawn_git(&mut echo_command()).unwrap();
            assert_eq!(
                managed.wait(Some(Duration::from_secs(5))).unwrap(),
                Outcome::Exited(0)
            );
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "20 fast-path spawns took {elapsed:?}; expected well under 2s"
        );
    }

    /// The strict path used for user-facing commands (Guard/Race/doctor
    /// probes) is allowed to be slower per call, but must still complete
    /// correctly and well within its own budget.
    #[test]
    fn strict_path_spawn_completes_correctly_and_promptly() {
        let start = Instant::now();
        let managed = Managed::spawn(&mut echo_command()).unwrap();
        assert_eq!(
            managed.wait(Some(Duration::from_secs(5))).unwrap(),
            Outcome::Exited(0)
        );
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "strict spawn took {:?}",
            start.elapsed()
        );
    }

    fn sleeper() -> Command {
        let mut cmd = Command::new(if cfg!(windows) { "cmd.exe" } else { "sh" });
        if cfg!(windows) {
            cmd.args(["/D", "/C", "ping -n 3 127.0.0.1 >NUL"]);
        } else {
            cmd.args(["-c", "sleep 2"]);
        }
        cmd.current_dir(std::env::temp_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }

    #[test]
    fn missing_or_retaken_pipes_are_errors_not_panics() {
        let mut managed = Managed::spawn(&mut echo_command()).unwrap();
        assert!(matches!(managed.stdout(), Err(Error::Operational(_))));
        assert!(matches!(managed.stderr(), Err(Error::Operational(_))));
        assert!(matches!(managed.stdin(), Err(Error::Operational(_))));
        managed.wait(Some(Duration::from_secs(5))).unwrap();

        let mut cmd = echo_command();
        cmd.stdout(Stdio::piped()).stderr(Stdio::inherit());
        let mut managed = Managed::spawn(&mut cmd).unwrap();
        let _out = managed.stdout().unwrap();
        assert!(matches!(managed.stdout(), Err(Error::Operational(_))));
        assert!(matches!(managed.stderr(), Err(Error::Operational(_))));
        managed.wait(Some(Duration::from_secs(5))).unwrap();
    }

    #[test]
    fn missing_cwd_is_not_git_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = echo_command();
        cmd.current_dir(dir.path().join("absent"));
        let err = Managed::spawn_git(&mut cmd).err().unwrap();
        assert!(matches!(&err, Error::Io { context, .. } if context.contains("working directory")));
        let mut cmd = Command::new("saw-my-agent-definitely-missing-program");
        cmd.current_dir(dir.path());
        assert!(matches!(
            Managed::spawn_git(&mut cmd),
            Err(Error::GitMissing)
        ));
        assert!(matches!(Managed::spawn(&mut cmd), Err(Error::Io { .. })));
    }

    #[test]
    fn deadline_boundary_and_priority() {
        let d = Duration::from_millis(10);
        assert!(!deadline_passed(d - Duration::from_nanos(1), Some(d)));
        assert!(deadline_passed(d, Some(d)));
        assert!(deadline_passed(Duration::ZERO, Some(Duration::ZERO)));
        assert!(!deadline_passed(Duration::MAX, None));
        // Zero limit: even a fast-exiting child is reported as timed out.
        let managed = Managed::spawn(&mut echo_command()).unwrap();
        assert_eq!(
            managed.wait(Some(Duration::ZERO)).unwrap(),
            Outcome::TimedOut
        );
        // Limit below one poll interval on a long-running child.
        let start = Instant::now();
        let managed = Managed::spawn(&mut sleeper()).unwrap();
        assert_eq!(
            managed.wait(Some(Duration::from_millis(1))).unwrap(),
            Outcome::TimedOut
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
