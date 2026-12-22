use super::*;
use serde_json::Value;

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
    assert_eq!(
        entries[1].parent_call.as_deref(),
        Some("t9"),
        "race subagent link"
    );
    assert_eq!(entries[0].parent_call, None);
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("SECRET-OUTPUT") && !raw.contains("boom"));
    let private = dir.path().join("private.jsonl");
    assert!(Recorder::create(&private, activity::RecordingMode::Off).is_none());
    assert!(!private.exists());
    let mut rec = Recorder::create(&private, activity::RecordingMode::Metadata).unwrap();
    let mut log = Vec::new();
    parse_with(stream.as_bytes(), &mut log, Some(&mut rec)).unwrap();
    rec.finish();
    let (entries, bad) = activity::load(&private).unwrap();
    assert_eq!((entries.len(), bad), (3, 0));
    assert!(
        entries
            .iter()
            .all(|e| e.input.is_null() && e.error.is_none())
    );
    for text in [
        String::from_utf8(log).unwrap(),
        fs::read_to_string(private).unwrap(),
    ] {
        assert!(!text.contains("npm test") && !text.contains("SECRET-OUTPUT"));
    }
}

/// V03-11: a non-null parent that is not a usable ID still marks the call
/// as a subagent call; only the link is lost.
#[test]
fn subagent_flag_follows_a_non_null_parent_even_without_a_usable_id() {
    let stream = concat!(
        r#"{"type":"assistant","parent_tool_use_id":7,"message":{"content":[{"type":"tool_use","id":"t1","name":"Read","input":{}}]}}"#,
        "\n",
        r#"{"type":"assistant","parent_tool_use_id":"bad id!","message":{"content":[{"type":"tool_use","id":"t2","name":"Read","input":{}}]}}"#,
        "\n",
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t3","name":"Read","input":{}}]}}"#,
        "\n",
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("activity.jsonl");
    let mut rec = Recorder::new(activity::Writer::create_new(&path).unwrap());
    parse_with(stream.as_bytes(), Vec::new(), Some(&mut rec)).unwrap();
    rec.finish();
    let (entries, _) = activity::load(&path).unwrap();
    let got: Vec<_> = entries
        .iter()
        .map(|e| (e.call_id.as_deref(), e.subagent, e.parent_call.as_deref()))
        .collect();
    assert_eq!(
        got,
        [
            (Some("t1"), true, None),
            (Some("t2"), true, None),
            (Some("t3"), false, None)
        ]
    );
}

/// Shaped as Maki 0.7.4 wrote it (E25): lower-case names, and no
/// `parent_tool_use_id` key on the main conversation.
#[test]
fn maki_subagents_are_counted_and_linked() {
    let stream = concat!(
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"task","input":{"prompt":"p"}}]}}"#,
        "\n",
        r#"{"type":"assistant","parent_tool_use_id":"t1","message":{"content":[{"type":"tool_use","id":"t2","name":"read","input":{"path":"a"}}]}}"#,
        "\n",
        r#"{"type":"user","parent_tool_use_id":"t1","message":{"content":[{"type":"tool_result","tool_use_id":"t2","content":"x"}]}}"#,
        "\n",
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"x"}]}}"#,
        "\n",
        r#"{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0,"usage":{"input_tokens":56,"output_tokens":819}}"#,
        "\n",
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("activity.jsonl");
    let mut rec = Recorder::new(activity::Writer::create_new(&path).unwrap());
    let m = parse_with(stream.as_bytes(), Vec::new(), Some(&mut rec)).unwrap();
    rec.finish();
    assert_eq!((m.subagents, m.cost_usd), (Some(1), None));
    let (entries, _) = activity::load(&path).unwrap();
    let got: Vec<_> = entries
        .iter()
        .map(|e| (e.tool.as_str(), e.subagent, e.parent_call.as_deref()))
        .collect();
    assert_eq!(got, [("task", false, None), ("read", true, Some("t1"))]);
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
            let message = metrics.drain_error.as_deref().unwrap();
            assert!(message.contains(if failed {
                "recording event"
            } else {
                "did not close"
            }));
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
fn stop_interrupts_an_open_idle_pipe() {
    const CHILD: &str = "SAW_TEST_IDLE_PIPE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        std::thread::sleep(Duration::from_secs(10));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.current_dir(dir.path())
        .args([
            "--exact",
            "runner::tests::stop_interrupts_an_open_idle_pipe",
        ])
        .env(CHILD, "1")
        .stdout(Stdio::piped());
    let mut child = Managed::spawn(&mut cmd).unwrap();
    let stdout = child.stdout().unwrap();
    prepare_pipe(&stdout).unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let mut reader = Interruptible {
            stdout,
            stop: &stop,
        };
        let worker = scope.spawn(move || std::io::copy(&mut reader, &mut std::io::sink()));
        std::thread::sleep(Duration::from_millis(100));
        stop.store(true, Ordering::Relaxed);
        let start = std::time::Instant::now();
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert!(start.elapsed() < Duration::from_secs(2));
    });
}

#[test]
fn disconnected_reader_is_not_a_timeout() {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    drop(tx);
    let (metrics, outcome) = finish(Outcome::Exited(7), rx, Duration::ZERO).unwrap();
    assert_eq!(outcome, Outcome::Exited(7));
    assert!(metrics.drain_error.unwrap().contains("unexpectedly"));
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
