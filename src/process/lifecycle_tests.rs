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
