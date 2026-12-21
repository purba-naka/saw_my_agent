use crate::activity::{self, Recorder};
use crate::{
    Error, Result,
    process::{Managed, Outcome},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
    cmd.current_dir(cwd)
        .args(["--print", "--output-format", "stream-json", "--verbose"]);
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
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    // Activity is an extra; failing to open its file must not fail the run.
    let recorder = activity::Writer::create_new(&events.with_file_name("activity.jsonl"))
        .ok()
        .map(Recorder::new);
    std::thread::spawn(move || {
        let mut recorder = recorder;
        let result = parse_with(BufReader::new(stdout), file, recorder.as_mut());
        if let Some(r) = recorder.as_mut() {
            r.finish();
        }
        let _ = tx.send(result);
    });
    let outcome = child.wait(Some(limit))?;
    finish(outcome, rx, Duration::from_secs(2))
}

fn finish(
    outcome: Outcome,
    rx: std::sync::mpsc::Receiver<Result<Metrics>>,
    timeout: Duration,
) -> Result<(Metrics, Outcome)> {
    let drain = rx
        .recv_timeout(timeout)
        .map_err(|_| Error::Operational("Agent stream did not close; worktree retained".into()))
        .and_then(|result| result);
    let mut metrics = match drain {
        Ok(metrics) => metrics,
        Err(_) if outcome != Outcome::Exited(0) => Metrics::default(),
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
mod tests {
    use super::*;

    #[test]
    fn result_records_cache_tokens_and_denial_count_only() {
        let event = br#"{"type":"result","is_error":false,"subtype":"success","total_cost_usd":0.006,"usage":{"input_tokens":4,"output_tokens":466,"cache_read_input_tokens":104411,"cache_creation_input_tokens":32404},"permission_denials":[{"tool_name":"Bash","tool_input":{"command":"SECRET-MARKER"}}]}"#;
        let mut log = Vec::new();
        let m = parse(&event[..], &mut log).unwrap();
        assert_eq!((m.input_tokens, m.output_tokens), (Some(4), Some(466)));
        assert_eq!(m.cache_read_tokens, Some(104_411));
        assert_eq!(m.cache_creation_tokens, Some(32_404));
        assert_eq!(m.permission_denials, Some(1));
        assert!(!String::from_utf8(log).unwrap().contains("SECRET-MARKER"));

        let m = parse(
            &br#"{"type":"result","is_error":false,"subtype":"success"}"#[..],
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            m.permission_denials, None,
            "absent must stay unknown, not 0"
        );
        assert_eq!(m.cache_read_tokens, None);
    }

    #[cfg(windows)]
    #[test]
    fn check_commands_ignore_lookalikes_in_the_worktree() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("hostname.cmd"), "@exit /b 7\r\n").unwrap();
        let limit = Duration::from_secs(30);
        assert_eq!(
            shell(dir.path(), "hostname", limit).unwrap(),
            Outcome::Exited(0),
            "the worktree's hostname.cmd must not shadow the system command"
        );
        assert_eq!(
            shell(dir.path(), ".\\hostname.cmd", limit).unwrap(),
            Outcome::Exited(7),
            "explicit paths must still run"
        );
    }

    /// Shape observed with Claude Code 2.1.350 when the main agent starts two
    /// subagents: `usage` is main-conversation only, `modelUsage` is
    /// the session total.
    #[test]
    fn subagent_session_totals_come_from_model_usage() {
        let stream = concat!(
            r#"{"type":"system","subtype":"init"}"#,
            "\n",
            r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","name":"Agent","input":{}},{"type":"tool_use","name":"Agent","input":{}}]}}"#,
            "\n",
            r#"{"type":"system","subtype":"task_started"}"#,
            "\n",
            r#"{"type":"assistant","parent_tool_use_id":"toolu_1","message":{"content":[{"type":"tool_use","name":"Agent","input":{}},{"type":"tool_use","name":"Write","input":{}}]}}"#,
            "\n",
            r#"{"type":"user","parent_tool_use_id":"toolu_1","message":{"content":[{"type":"tool_result"}]}}"#,
            "\n",
            r#"{"type":"system","subtype":"task_notification"}"#,
            "\n",
            r#"{"type":"result","is_error":false,"subtype":"success","total_cost_usd":0.0159,"usage":{"input_tokens":4,"output_tokens":940,"cache_read_input_tokens":61269,"cache_creation_input_tokens":30356},"modelUsage":{"claude-haiku-5-5":{"inputTokens":10,"outputTokens":2000,"cacheReadInputTokens":160000,"cacheCreationInputTokens":30000},"claude-other":{"inputTokens":2,"outputTokens":404,"cacheReadInputTokens":8065,"cacheCreationInputTokens":356}}}"#,
            "\n",
        );
        let mut log = Vec::new();
        let m = parse(stream.as_bytes(), &mut log).unwrap();
        assert_eq!((m.input_tokens, m.output_tokens), (Some(12), Some(2404)));
        assert_eq!(m.cache_read_tokens, Some(168_065));
        assert_eq!(m.cache_creation_tokens, Some(30_356));
        assert_eq!(m.subagents, Some(2), "only top-level Agent calls count");
        let kinds = String::from_utf8(log).unwrap();
        assert_eq!(
            kinds.matches("tool_call").count(),
            4,
            "subagent tool calls are still events"
        );

        let partial = r#"{"type":"result","usage":{"output_tokens":9},"modelUsage":{"a":{"outputTokens":5},"b":{}}}"#;
        let m = parse(partial.as_bytes(), Vec::new()).unwrap();
        assert_eq!(m.input_tokens, None, "no source for input: unknown");
        assert_eq!(
            m.output_tokens,
            Some(9),
            "partial modelUsage falls back to usage"
        );

        let m = parse(&b"{\"type\":\"assistant\"}\n"[..], Vec::new()).unwrap();
        assert_eq!(m.subagents, None, "no result event: unknown, not 0");
    }

    #[test]
    fn tool_calls_are_recorded_with_input_but_not_output() {
        let stream = concat!(
            r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"npm test"}}]}}"#,
            "\n",
            r#"{"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result","tool_use_id":"t1","is_error":false,"content":"SECRET-OUTPUT"}]}}"#,
            "\n",
            r#"{"type":"assistant","parent_tool_use_id":"t9","message":{"content":[{"type":"tool_use","id":"t2","name":"mcp__github__get_issue","input":{"n":7}}]}}"#,
            "\n",
            r#"{"type":"user","parent_tool_use_id":"t9","message":{"content":[{"type":"tool_result","tool_use_id":"t2","is_error":true,"content":"boom"}]}}"#,
            "\n",
            r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","id":"t3","name":"Edit","input":{"file_path":"a.js"}}]}}"#,
            "\n",
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activity.jsonl");
        let mut rec = Recorder::new(activity::Writer::create_new(&path).unwrap());
        let m = parse_with(stream.as_bytes(), Vec::new(), Some(&mut rec)).unwrap();
        rec.finish();
        assert_eq!(m.dropped_events, 0);
        let (entries, bad) = activity::load(&path).unwrap();
        assert_eq!(bad, 0);
        let got: Vec<_> = entries
            .iter()
            .map(|e| (e.tool.as_str(), e.ok, e.subagent))
            .collect();
        assert_eq!(
            got,
            [
                ("Bash", Some(true), false),
                ("mcp__github__get_issue", Some(false), true),
                ("Edit", None, false)
            ]
        );
        assert_eq!(entries[0].input["command"], "npm test");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("SECRET-OUTPUT") && !raw.contains("boom"));
    }

    #[test]
    fn permission_mode_must_be_a_plain_word() {
        for ok in ["acceptEdits", "bypassPermissions", "plan"] {
            assert!(validate_permission_mode(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "--yolo",
            "accept Edits",
            "a=b",
            "acceptEdits;rm",
            &"a".repeat(33),
        ] {
            assert!(validate_permission_mode(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn session_id_validation() {
        assert!(valid_session_id("abc-123"));
        assert!(valid_session_id(&"a".repeat(128)));
        assert!(!valid_session_id(&"a".repeat(129)));
        for bad in ["", "a b", "a/b", "a_b", "..", "é"] {
            assert!(!valid_session_id(bad), "{bad:?}");
        }
        let mut log = Vec::new();
        let m = parse(&br#"{"type":"result","session_id":""}"#[..], &mut log).unwrap();
        assert_eq!(m.session_id, None);
    }

    #[test]
    fn projects_known_blocks_in_order() {
        let fixture = br#"{"type":"assistant","message":{"content":[{"type":"text","text":"private"},{"type":"tool_use","input":"private"},{"type":"unknown"},{"type":"tool_use"}]}}
{"type":"user","message":{"content":[null,{"type":"tool_result","content":"private"}]}}
{"type":"result","subtype":"success","is_error":false}"#;
        let mut log = Vec::new();
        let metrics = parse(&fixture[..], &mut log).unwrap();
        assert!(metrics.completed);
        assert_eq!(metrics.dropped_events, 0);
        let events: Vec<Value> = log
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        let kinds = ["text", "tool_call", "tool_call", "tool_result", "result"];
        assert_eq!(events.len(), kinds.len());
        for (i, kind) in kinds.iter().enumerate() {
            assert_eq!(events[i], json!({"v":1,"seq":i+1,"kind":kind}));
        }
    }

    #[test]
    fn failed_child_outcome_survives_pending_or_failed_parser() {
        for outcome in [Outcome::TimedOut, Outcome::Cancelled, Outcome::Exited(1)] {
            for failed in [false, true] {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                if failed {
                    let mut full = [0u8; 0];
                    let result = parse(&br#"{"type":"result"}"#[..], &mut full[..]);
                    assert!(result.is_err());
                    tx.send(result).unwrap();
                }
                let (metrics, actual) = finish(outcome, rx, Duration::ZERO).unwrap();
                assert_eq!(actual, outcome);
                assert!(!metrics.completed);
                assert_eq!(metrics.input_tokens, None);
            }
        }
        let (_tx, rx) = std::sync::mpsc::sync_channel(1);
        assert!(matches!(
            finish(Outcome::Exited(0), rx, Duration::ZERO),
            Err(Error::Operational(_))
        ));
    }

    #[test]
    fn parser_drains_oversized_event_and_keeps_final_result() {
        let mut data = vec![b'x'; 1024 * 1024 + 1];
        data.extend_from_slice(b"\nINVALID\n");
        data.extend_from_slice(
            br#"{"type":"result","is_error":false,"subtype":"success","total_cost_usd":0}"#,
        );
        let mut log = Vec::new();
        let m = parse(data.as_slice(), &mut log).unwrap();
        assert!(m.completed);
        assert_eq!(m.dropped_events, 2);
        assert_eq!(m.cost_usd, None);
        assert!(log.len() < 128);
    }
}
