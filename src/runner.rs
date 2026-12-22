use crate::activity::{self, Recorder};
use crate::{
    Error, Result,
    process::{Managed, Outcome},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use std::{
    fs,
    io::{BufReader, Write},
    path::Path,
    process::{Command, Stdio},
};

mod stream;

#[cfg(test)]
use stream::valid_session_id;
use stream::{parse, parse_with};

const MAX_PERMISSION_MODE_LEN: usize = 32;
/// Pause between polls of an idle agent pipe.
const PIPE_POLL: Duration = Duration::from_millis(10);
/// How long the stream reader may take after the agent process has ended.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default, Serialize, Deserialize)]
pub struct Metrics {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Prompt-cache tokens reported separately from `input_tokens`.
    #[serde(default)]
    pub cache_read_tokens: Option<u64>,
    #[serde(default)]
    pub cache_creation_tokens: Option<u64>,
    /// Number of tool uses the agent's permission policy refused (count only;
    /// the denied tool inputs are never stored).
    #[serde(default)]
    pub permission_denials: Option<u64>,
    /// Subagents the main conversation started (Agent/Task tool calls), known
    /// only once the final result event arrives.
    #[serde(default)]
    pub subagents: Option<u64>,
    pub cost_usd: Option<f64>,
    pub session_id: Option<String>,
    pub completed: bool,
    #[serde(default)]
    pub dropped_events: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain_error: Option<String>,
}

pub fn validate(spec: &str) -> Result<()> {
    let (kind, model) = spec.split_once(':').unwrap_or((spec, "default"));
    if !model.is_empty()
        && (matches!(kind, "claude" | "maki")
            || (kind == "mock" && matches!(model, "pass" | "fail")))
    {
        Ok(())
    } else {
        Err(Error::Usage(format!(
            "Invalid agent: {spec}. Use claude[:model], maki[:model], mock:pass or mock:fail"
        )))
    }
}

/// Permission modes are forwarded verbatim to the agent, which validates the
/// value itself. Restricting to ASCII letters keeps it a single plain value
/// that can never be read as another flag.
pub fn validate_permission_mode(mode: &str) -> Result<()> {
    if !mode.is_empty()
        && mode.len() <= MAX_PERMISSION_MODE_LEN
        && mode.bytes().all(|b| b.is_ascii_alphabetic())
    {
        Ok(())
    } else {
        Err(Error::Usage(format!(
            "Invalid permission mode: {mode:?}. Use the agent's mode name, e.g. acceptEdits"
        )))
    }
}

pub fn shell(cwd: &Path, script: &str, limit: Duration) -> Result<Outcome> {
    #[cfg(windows)]
    let mut cmd = Command::new("cmd.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.args(["/D", "/S", "/C"])
            .raw_arg(format!("\"{script}\""));
        // cmd.exe resolves bare command names in the current directory before
        // PATH, so a worktree file such as `node.cmd` or `test.js` (run via
        // Windows Script Host) would replace the user's `node`/`test` and
        // could fake a passing check (observed with a real agent run). This
        // documented switch disables that lookup; explicit paths still work.
        cmd.env("NoDefaultCurrentDirectoryInExePath", "1");
    }
    #[cfg(not(windows))]
    let mut cmd = Command::new("sh");
    #[cfg(not(windows))]
    cmd.args(["-c", script]);
    crate::git::isolate_repository(&mut cmd);
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    Managed::spawn(&mut cmd)?.wait(Some(limit))
}

pub fn run(
    cwd: &Path,
    spec: &str,
    prompt: &str,
    events: &Path,
    limit: Duration,
    permission_mode: Option<&str>,
    recording: activity::RecordingMode,
) -> Result<(Metrics, Outcome)> {
    validate(spec)?;
    if let Some(mode) = permission_mode {
        validate_permission_mode(mode)?;
    }
    let file = fs::File::create_new(events).map_err(|e| Error::io("creating event log", e))?;
    if spec.starts_with("mock:") {
        let pass = spec == "mock:pass";
        fs::File::create_new(cwd.join("mock-result.txt"))
            .and_then(|mut f| f.write_all(spec.as_bytes()))
            .map_err(|e| Error::io("mock output", e))?;
        let fixture=json!({"type":"result","is_error":!pass,"subtype":if pass{"success"}else{"error"},"total_cost_usd":0,"usage":{"input_tokens":5,"output_tokens":3}}).to_string();
        return Ok((
            parse(fixture.as_bytes(), file)?,
            Outcome::Exited(i32::from(!pass)),
        ));
    }
    let (name, model) = spec
        .split_once(':')
        .map_or((spec, None), |(a, b)| (a, Some(b)));
    let mut cmd = Command::new(name);
    crate::git::isolate_repository(&mut cmd);
    cmd.env("SAW_RACE_CHILD", "1").current_dir(cwd).args([
        "--print",
        "--output-format",
        "stream-json",
        "--verbose",
    ]);
    if let Some(m) = model {
        cmd.args(["--model", m]);
    }
    if let Some(mode) = permission_mode {
        cmd.args(["--permission-mode", mode]);
    }
    cmd.args(["--", prompt])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = Managed::spawn(&mut cmd)?;
    let stdout = child.stdout()?;
    prepare_pipe(&stdout).map_err(|e| Error::io("preparing agent stdout", e))?;
    // Activity is optional; open failures must not fail the run.
    let mut recorder = Recorder::create(&events.with_file_name("activity.jsonl"), recording);
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let reader = Interruptible {
            stdout,
            stop: &stop,
        };
        let worker = scope.spawn(move || {
            let result = parse_with(BufReader::new(reader), file, recorder.as_mut());
            if let Some(r) = recorder.as_mut() {
                r.finish();
            }
            let _ = tx.send(result);
        });
        let result = child
            .wait(Some(limit))
            .and_then(|outcome| finish(outcome, rx, DRAIN_TIMEOUT));
        // Even a wait error must release a reader stalled on an inherited pipe.
        stop.store(true, Ordering::Relaxed);
        let _ = worker.join(); // panic before send is reported as channel disconnect
        result
    })
}

struct Interruptible<'a> {
    stdout: std::process::ChildStdout,
    stop: &'a AtomicBool,
}

impl std::io::Read for Interruptible<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::ErrorKind;
        while !self.stop.load(Ordering::Relaxed) {
            match read_available(&mut self.stdout, buf) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(PIPE_POLL);
                }
                other => return other,
            }
        }
        Err(ErrorKind::TimedOut.into())
    }
}

#[cfg(unix)]
fn prepare_pipe(stdout: &std::process::ChildStdout) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = stdout.as_raw_fd();
    // SAFETY: stdout owns the live read descriptor; preserve its other flags.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn read_available(
    stdout: &mut std::process::ChildStdout,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    std::io::Read::read(stdout, buf)
}

#[cfg(windows)]
fn prepare_pipe(_: &std::process::ChildStdout) -> std::io::Result<()> {
    Ok(())
}

#[cfg(windows)]
fn read_available(
    stdout: &mut std::process::ChildStdout,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    use std::{io, os::windows::io::AsRawHandle, ptr::null_mut};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn PeekNamedPipe(
            pipe: *mut std::ffi::c_void,
            buffer: *mut std::ffi::c_void,
            size: u32,
            read: *mut u32,
            available: *mut u32,
            remaining: *mut u32,
        ) -> i32;
    }
    let mut available = 0;
    // SAFETY: stdout keeps the handle live and only the available count is requested.
    if unsafe {
        PeekNamedPipe(
            stdout.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::BrokenPipe {
            Ok(0)
        } else {
            Err(error)
        };
    }
    if available == 0 {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    // This is the sole reader, so these bytes cannot disappear before ReadFile.
    let n = buf.len().min(available as usize);
    io::Read::read(stdout, &mut buf[..n])
}

fn finish(
    outcome: Outcome,
    rx: std::sync::mpsc::Receiver<Result<Metrics>>,
    timeout: Duration,
) -> Result<(Metrics, Outcome)> {
    let drain = rx
        .recv_timeout(timeout)
        .map_err(|error| match error {
            std::sync::mpsc::RecvTimeoutError::Timeout => {
                Error::Operational("Agent stream did not close; worktree retained".into())
            }
            std::sync::mpsc::RecvTimeoutError::Disconnected => {
                Error::Operational("Agent stream reader stopped unexpectedly".into())
            }
        })
        .and_then(|result| result);
    let mut metrics = match drain {
        Ok(metrics) => metrics,
        Err(error) if outcome != Outcome::Exited(0) => Metrics {
            drain_error: Some(error.to_string()),
            ..Metrics::default()
        },
        Err(error) => return Err(error),
    };
    metrics.completed &= outcome == Outcome::Exited(0);
    Ok((metrics, outcome))
}

#[cfg(test)]
mod tests;
