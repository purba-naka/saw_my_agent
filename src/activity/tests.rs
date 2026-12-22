mod coverage;
mod log_values;
mod settings;
mod tools;
mod truncation;

use std::fs;

use serde_json::{Value, json};

use super::reader::read_log;
use super::*;
use crate::store::Repo;

#[test]
fn invalid_utf8_does_not_hide_valid_calls() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("activity.jsonl");
    fs::write(
        &path,
        b"\xff\n{\"v\":1,\"ts_ms\":1,\"tool\":\"Read\",\"input\":{},\"subagent\":false}\n",
    )
    .unwrap();
    let (calls, bad) = load(&path).unwrap();
    assert_eq!((calls.len(), bad), (1, 1));
}

fn entry(tool: &str, input: Value) -> Entry {
    Entry {
        state: None,
        call_id: None,
        agent_id: None,
        agent_type: None,
        guard_id: None,
        v: 1,
        ts_ms: 1,
        tool: tool.into(),
        input,
        ok: Some(true),
        duration_ms: Some(5),
        error: None,
        subagent: false,
        ..Entry::default()
    }
}

#[test]
fn huge_inputs_keep_a_preview_and_small_ones_stay_whole() {
    let small = json!({"command": "ls"});
    assert_eq!(cap_input("Write", small.clone()), small);
    let big = json!({"content": "é".repeat(MAX_INPUT_BYTES)});
    let capped = cap_input("Write", big);
    assert_eq!(capped["_truncated"], true);
    assert!(capped["preview"].as_str().unwrap().len() <= PREVIEW_BYTES);
    assert!(capped["_bytes"].as_u64().unwrap() > MAX_INPUT_BYTES as u64);
}

#[test]
fn recorder_pairs_results_and_keeps_unfinished_calls_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.jsonl");
    let mut r = Recorder::new(Writer::create_new(&path).unwrap());
    r.tool_use("t1", "Bash", &json!({"command": "npm test"}), false, None);
    r.tool_use(
        "t2",
        "Edit",
        &json!({"file_path": "a.js"}),
        true,
        Some("t9"),
    );
    r.tool_use("t3", "mcp__github__create_issue", &json!({}), false, None);
    r.tool_result("t1", false);
    r.tool_result("t2", true);
    r.tool_result("unknown-id", false);
    r.finish();
    let (entries, bad) = load(&path).unwrap();
    assert_eq!(bad, 0);
    assert_eq!(entries.len(), 3);
    assert_eq!(
        (entries[0].tool.as_str(), entries[0].ok),
        ("Bash", Some(true))
    );
    assert_eq!(
        (entries[1].tool.as_str(), entries[1].ok),
        ("Edit", Some(false))
    );
    assert!(entries[1].subagent);
    assert_eq!(entries[2].ok, None, "no result seen: unknown, not success");
    assert_eq!(mcp_server(&entries[2].tool), Some("github"));
    assert!(is_mcp(&entries[2].tool) && !is_mcp("Bash"));
}

#[test]
fn repeated_subagent_stops_collapse_and_calls_learn_the_agent_kind() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let line = |extra: Value| {
        let mut v = json!({"v": 2, "session_id": "s", "ts_ms": 1});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v.to_string() + "\n"
    };
    let text = [
        json!({"event": "SessionStart"}),
        json!({"event": "SubagentStart", "agent_id": "a1", "agent_type": "general-purpose"}),
        json!({"event": "PreToolUse", "tool": "Read", "input": null, "call_id": "c1", "agent_id": "a1", "subagent": true, "state": "running"}),
        json!({"event": "PostToolUse", "tool": "Read", "input": null, "call_id": "c1", "agent_id": "a1", "subagent": true, "state": "success", "ok": true}),
        json!({"event": "SubagentStop", "agent_id": "a1", "agent_type": "general-purpose"}),
        json!({"event": "SubagentStop", "agent_id": "a1"}),
        json!({"event": "SubagentStop"}),
        json!({"event": "SubagentStop", "agent_id": "internal1"}),
        json!({"event": "SubagentStop", "agent_id": "gap1", "agent_type": "Explore"}),
        json!({"event": "SessionEnd"}),
    ]
    .into_iter()
    .map(line)
    .collect::<String>();
    fs::write(&path, text).unwrap();
    let log = read_log(&path, Some("s"), READ_LIMIT).unwrap();
    let events: Vec<_> = log.lifecycle.iter().map(|m| m.event.as_str()).collect();
    assert_eq!(
        events,
        [
            "SessionStart",
            "SubagentStart",
            "SubagentStop",
            "SubagentStop",
            "SessionEnd"
        ],
        "internal agent stop dropped; a typed stop without a recorded start is kept"
    );
    assert_eq!(log.lifecycle[3].agent_id.as_deref(), Some("gap1"));
    assert_eq!(log.entries.len(), 1);
    assert_eq!(
        log.entries[0].agent_type.as_deref(),
        Some("general-purpose")
    );
    assert_eq!(log.entries[0].state.as_deref(), Some("success"));

    fs::write(&path, line(json!({"event": "SubagentStop"}))).unwrap();
    let alone = read_log(&path, Some("s"), READ_LIMIT).unwrap();
    assert_eq!(
        alone.lifecycle.len(),
        1,
        "a lone stop is evidence, not a duplicate"
    );
}

#[test]
fn durations_and_agent_kinds_are_readable() {
    assert_eq!(format_duration(850), "850ms");
    assert_eq!(format_duration(3_500), "3.5s");
    assert_eq!(format_duration(132_000), "2m12s");
    assert_eq!(
        agent_name("my-plugin:reviewer").as_deref(),
        Some("my-plugin:reviewer")
    );
    assert_eq!(agent_name("two words"), None);
    assert_eq!(agent_name(""), None);
}

#[test]
fn markers_use_a_small_reserve_beyond_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.jsonl");
    let mut w = Writer::create_new(&path).unwrap();
    w.bytes = MAX_FILE_BYTES;
    w.write(&json!({"v": 2}));
    assert_eq!(w.dropped, 1);
    w.write_marker(&json!({"v": 2, "event": "SessionEnd"}));
    assert_eq!(w.dropped, 1);
    w.bytes = READ_LIMIT;
    w.write_marker(&json!({"v": 2}));
    assert_eq!(w.dropped, 2);
}

#[test]
fn unresolved_limit_does_not_count_finished_calls() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.jsonl");
    let mut text = String::new();
    for i in 0..(MAX_PENDING + 5) {
        for state in ["running", "success"] {
            text.push_str(&format!(
                "{{\"v\":2,\"event\":\"PostToolUse\",\"session_id\":\"s\",\"ts_ms\":1,\"tool\":\"Read\",\"input\":null,\"call_id\":\"c{i}\",\"state\":\"{state}\"}}\n"
            ));
        }
    }
    fs::write(&path, text).unwrap();
    let (entries, bad) = load(&path).unwrap();
    assert_eq!((entries.len(), bad), (MAX_PENDING + 5, 0));
}

#[test]
fn writer_stops_at_the_cap_and_counts_drops() {
    let dir = tempfile::tempdir().unwrap();
    let mut w = Writer::create_new(&dir.path().join("a.jsonl")).unwrap();
    w.bytes = MAX_FILE_BYTES - 10;
    w.write(&entry("Bash", json!({})));
    assert_eq!(w.dropped, 1);
    assert_eq!(w.bytes, MAX_FILE_BYTES - 10);
}

#[test]
fn describe_names_the_target_and_escapes_controls() {
    assert_eq!(
        describe(&entry("Edit", json!({"file_path": "src/a.js"}))),
        "src/a.js"
    );
    let d = describe(&entry("Bash", json!({"command": "echo \u{1b}[31mx\n  y"})));
    assert!(!d.contains('\u{1b}') && !d.contains('\n'), "{d:?}");
    assert!(d.starts_with("echo "));
    let d = describe(&entry("mcp__x__y", json!({"q": 1})));
    assert_eq!(d, r#"{"q":1}"#);
}

#[test]
fn summary_orders_by_count_then_name() {
    let es = [
        entry("Edit", json!({})),
        entry("Bash", json!({})),
        entry("Bash", json!({})),
    ];
    assert_eq!(summary(&es), [("Bash".into(), 2), ("Edit".into(), 1)]);
}

#[test]
fn hook_payloads_are_recorded_and_other_events_ignored() {
    let t = crate::race::common::TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    let ok = br#"{"session_id":"abc-1","cwd":"x","hook_event_name":"PostToolUse","tool_name":"Bash","tool_input":{"command":"node --version"},"tool_response":{"stdout":"SECRET-OUTPUT"},"duration_ms":268}"#;
    record_hook(ok, t.path()).unwrap();
    let fail = br#"{"session_id":"abc-1","hook_event_name":"PostToolUseFailure","tool_name":"Read","tool_input":{"file_path":"nope"},"error":"File does not exist","is_interrupt":false}"#;
    record_hook(fail, t.path()).unwrap();
    record_hook(
        br#"{"session_id":"abc-1","hook_event_name":"SessionStart"}"#,
        t.path(),
    )
    .unwrap();
    assert!(record_hook(b"not json", t.path()).is_err());
    assert!(
        record_hook(
            br#"{"session_id":"../x","hook_event_name":"PostToolUse","tool_name":"Bash"}"#,
            t.path()
        )
        .is_err()
    );

    let sessions = discover(&repo).unwrap();
    assert_eq!(sessions.len(), 1);
    let s = &sessions[0];
    assert_eq!(s.label, "hook abc-1");
    assert_eq!(s.entries.len(), 2);
    assert_eq!(
        (s.entries[0].ok, s.entries[0].duration_ms),
        (Some(true), Some(268))
    );
    assert_eq!(s.entries[1].ok, Some(false));
    assert_eq!(s.entries[1].error.as_deref(), Some("File does not exist"));
    let raw = fs::read_to_string(activity_dir(&repo).join("abc-1.jsonl")).unwrap();
    assert!(
        !raw.contains("SECRET-OUTPUT"),
        "tool output must not be stored"
    );
}

#[test]
fn hostile_tool_names_cannot_reach_the_terminal() {
    let t = crate::race::common::TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    let evil = r#"{"session_id":"e","hook_event_name":"PostToolUse","tool_name":"Ba\u001b[2Jsh\u202e","tool_input":{}}"#;
    record_hook(evil.as_bytes(), t.path()).unwrap();
    let sessions = discover(&repo).unwrap();
    let tool = &sessions[0].entries[0].tool;
    assert!(
        !tool.contains('\u{1b}') && !tool.contains('\u{202e}'),
        "{tool:?}"
    );
    let text = render_text(&sessions, true, false);
    assert!(
        !text.contains('\u{1b}') && !text.contains('\u{202e}'),
        "{text:?}"
    );
}

#[test]
fn corrupt_lines_are_counted_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.jsonl");
    let good = serde_json::to_string(&entry("Bash", json!({}))).unwrap();
    fs::write(&p, format!("{good}\n{{broken\n\n{good}\n")).unwrap();
    let (e, bad) = load(&p).unwrap();
    assert_eq!((e.len(), bad), (2, 1));
}

#[test]
fn text_outline_shows_calls_and_expands_inputs_safely() {
    let mut failing = entry("mcp__github__get_issue", json!({"n": 7}));
    failing.ok = Some(false);
    failing.error = Some("not found".into());
    let mut unknown = entry("Edit", json!({"file_path": "a.js", "old": "\u{1b}[31mx"}));
    unknown.ok = None;
    unknown.subagent = true;
    let s = Session {
        source: Source::Hook,
        label: "hook abc".into(),
        started_ms: 1_700_000_000_000,
        ended_ms: None,
        lifecycle: vec![],
        entries: vec![
            entry("Bash", json!({"command": "npm test"})),
            failing,
            unknown,
        ],
        unreadable_lines: 1,
        log_full: false,
        shared_guard: false,
        not_loaded: false,
    };
    let short = render_text(std::slice::from_ref(&s), false, false);
    assert!(
        short.contains("hook abc") && short.contains("3 call(s)"),
        "{short}"
    );
    assert!(
        short.contains("1 failed") && short.contains("1 unreadable"),
        "{short}"
    );
    assert!(short.contains("\u{2713} Bash  npm test"), "{short}");
    assert!(short.contains("\u{2717} mcp__github__get_issue"), "{short}");
    assert!(
        short.contains("? \u{21b3} Edit"),
        "unknown outcome and subagent marked: {short}"
    );
    assert!(
        !short.contains("\"n\": 7"),
        "pretty inputs only when expanded"
    );
    let long = render_text(std::slice::from_ref(&s), true, false);
    assert!(
        long.contains("error: not found") && long.contains("\"n\": 7"),
        "{long}"
    );
    assert!(
        !long.contains('\u{1b}'),
        "control characters must be escaped"
    );
    assert!(render_text(&[s], false, true).contains("\u{1b}[1mhook abc"));
}
