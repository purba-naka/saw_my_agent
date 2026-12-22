use crate::activity::{self, Recorder};
use crate::{
    Error, Result,
    process::{Managed, Outcome},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
};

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
    if !mode.is_empty() && mode.len() <= 32 && mode.bytes().all(|b| b.is_ascii_alphabetic()) {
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
            .and_then(|outcome| finish(outcome, rx, Duration::from_secs(2)));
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
                    std::thread::sleep(Duration::from_millis(10));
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

/// Sum of one counter across every model in `modelUsage`. Unknown (None)
/// if the map is absent or empty, or any model lacks the counter: a partial
/// sum would look exact while undercounting.
fn model_usage_sum(result: &Value, key: &str) -> Option<u64> {
    let models = result["modelUsage"].as_object().filter(|m| !m.is_empty())?;
    models.values().map(|m| m[key].as_u64()).sum()
}

fn parse(reader: impl BufRead, log: impl Write) -> Result<Metrics> {
    parse_with(reader, log, None)
}

fn parse_with(
    mut reader: impl BufRead,
    mut log: impl Write,
    mut activity: Option<&mut Recorder>,
) -> Result<Metrics> {
    let mut m = Metrics::default();
    const MAX_LINE: usize = 1024 * 1024;
    const MAX_EVENTS: usize = 100_000;
    let mut line = Vec::new();
    let mut stored = 0;
    let mut subagents = 0u64;
    let mut record = |kind: &str, metrics: &mut Metrics| -> Result<()> {
        if stored >= MAX_EVENTS {
            metrics.dropped_events += 1;
            return Ok(());
        }
        stored += 1;
        writeln!(log, "{}", json!({"v":1,"seq":stored,"kind":kind}))
            .map_err(|e| Error::io("recording event", e))
    };
    loop {
        line.clear();
        let mut oversized = false;
        loop {
            let chunk = reader
                .fill_buf()
                .map_err(|e| Error::io("reading event", e))?;
            if chunk.is_empty() {
                break;
            }
            let newline = chunk.iter().position(|&b| b == b'\n');
            let take = newline.map_or(chunk.len(), |n| n + 1);
            if !oversized && line.len() + take <= MAX_LINE {
                line.extend_from_slice(&chunk[..take]);
            } else {
                oversized = true;
            }
            reader.consume(take);
            if newline.is_some() {
                break;
            }
        }
        if oversized {
            m.dropped_events += 1;
            continue;
        }
        if line.is_empty() {
            break;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&line) else {
            m.dropped_events += 1;
            continue;
        };
        let kind = match v["type"].as_str() {
            Some("result") => {
                m.completed = v["is_error"] == false && v["subtype"] == "success";
                m.session_id = v["session_id"]
                    .as_str()
                    .filter(|s| valid_session_id(s))
                    .map(str::to_owned);
                // `usage` covers only the main conversation; `modelUsage` covers
                // the whole session including subagents and matches
                // `total_cost_usd` (observed with Claude Code 2.1.350), so prefer it.
                let usage = &v["usage"];
                m.input_tokens =
                    model_usage_sum(&v, "inputTokens").or(usage["input_tokens"].as_u64());
                m.output_tokens =
                    model_usage_sum(&v, "outputTokens").or(usage["output_tokens"].as_u64());
                m.cache_read_tokens = model_usage_sum(&v, "cacheReadInputTokens")
                    .or(usage["cache_read_input_tokens"].as_u64());
                m.cache_creation_tokens = model_usage_sum(&v, "cacheCreationInputTokens")
                    .or(usage["cache_creation_input_tokens"].as_u64());
                m.subagents = Some(subagents);
                m.permission_denials = v["permission_denials"].as_array().map(|a| a.len() as u64);
                m.cost_usd = v["total_cost_usd"].as_f64().filter(|x| *x > 0.0);
                "result"
            }
            Some("system") if v["subtype"] == "init" => "session_started",
            Some("assistant" | "user") => {
                let top_level = v["parent_tool_use_id"].is_null();
                if let Some(blocks) = v["message"]["content"].as_array() {
                    for block in blocks {
                        if top_level
                            && block["type"] == "tool_use"
                            && matches!(block["name"].as_str(), Some("Agent" | "Task"))
                        {
                            subagents += 1;
                        }
                        if let Some(rec) = activity.as_mut() {
                            match block["type"].as_str() {
                                Some("tool_use") => rec.tool_use(
                                    block["id"].as_str().unwrap_or(""),
                                    block["name"].as_str().unwrap_or("unknown"),
                                    &block["input"],
                                    !top_level,
                                    v["parent_tool_use_id"].as_str(),
                                ),
                                Some("tool_result") => rec.tool_result(
                                    block["tool_use_id"].as_str().unwrap_or(""),
                                    block["is_error"] == true,
                                ),
                                _ => {}
                            }
                        }
                        let kind = match block["type"].as_str() {
                            Some("tool_use") => "tool_call",
                            Some("tool_result") => "tool_result",
                            Some("text") => "text",
                            _ => continue,
                        };
                        record(kind, &mut m)?;
                    }
                }
                continue;
            }
            _ => continue,
        };
        record(kind, &mut m)?;
    }
    Ok(m)
}

/// `all` is vacuously true for "", so emptiness must be rejected explicitly.
fn valid_session_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[cfg(test)]
mod tests;
