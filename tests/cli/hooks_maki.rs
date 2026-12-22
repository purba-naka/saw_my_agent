//! `hook --maki`: the payload file, its scope and the printed plugin.

use crate::common::TempRepo;
use crate::helpers::*;
use serde_json::{Value, json};
use std::fs;

fn payload(input: &Value) -> Vec<u8> {
    json!({
        "session_id": "CiGXN7PPpnjq5p42rQBJ8",
        "hook_event_name": "PostToolUse",
        "tool_name": "edit",
        "tool_use_id": "toolu_1",
        "tool_input": input,
        "duration_ms": 5,
    })
    .to_string()
    .into_bytes()
}

fn activity(t: &TempRepo) -> Value {
    serde_json::from_str(&stdout(&run(t.path(), &["--json", "activity"]))).unwrap()
}

#[test]
fn payload_file_is_recorded_and_a_bad_one_is_silent() {
    let t = TempRepo::new();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("event.json");
    let path = file.to_str().unwrap();
    let args = ["hook", "--maki", "--payload-file", path];
    for bad in [None, Some(&b"not json"[..]), Some(b"")] {
        if let Some(bytes) = bad {
            fs::write(&file, bytes).unwrap();
        }
        let out = run(t.path(), &args);
        assert_eq!(out.status.code(), Some(0));
        assert!(out.stdout.is_empty() && out.stderr.is_empty());
    }
    assert_eq!(activity(&t), json!([]));

    fs::write(&file, payload(&json!({"path": "a.rs"}))).unwrap();
    assert_eq!(run(t.path(), &args).status.code(), Some(0));
    let call = &activity(&t)[0]["entries"][0];
    assert_eq!((&call["tool"], &call["ok"]), (&json!("edit"), &json!(true)));
    assert_eq!(call["input"]["path"], "a.rs");
}

#[test]
fn a_file_of_events_is_recorded_in_order_with_their_own_times() {
    let t = TempRepo::new();
    let event = |name: &str, id: u64, ts: f64| {
        json!({
            "session_id": "s", "hook_event_name": name, "tool_name": "read",
            "tool_use_id": format!("t{id}"), "tool_input": {"path": "a\nb"}, "ts_ms": ts,
        })
        .to_string()
    };
    let mut lines = vec![event("SessionStart", 0, 1000.0)];
    lines.extend((1..=60).map(|i| event("PreToolUse", i, 1000.0 + i as f64)));
    lines.push("not json".into());
    lines.extend((1..=60).map(|i| event("PostToolUse", i, 2000.0 + i as f64)));
    lines.push(event("SessionEnd", 0, 1e18));
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("events.jsonl");
    fs::write(&file, lines.join("\n")).unwrap();
    let path = file.to_str().unwrap();
    let out = run(t.path(), &["hook", "--maki", "--payload-file", path]);
    assert_eq!(out.status.code(), Some(0));

    let session = &activity(&t)[0];
    let calls = session["entries"].as_array().unwrap();
    assert_eq!(calls.len(), 60);
    assert!(calls.iter().all(|c| c["ok"] == true));
    assert_eq!(calls[59]["ts_ms"], 1060);
    assert_eq!(session["started_ms"], 1000);
    let ended = session["ended_ms"].as_u64().unwrap();
    assert!(
        (2060..1_000_000_000_000_000).contains(&ended),
        "not in the future"
    );
    assert!(t.exists(".git/saw/activity/s.owner"));
}

#[test]
fn global_scope_is_metadata_only_and_ignores_the_claude_hook() {
    let t = TempRepo::new();
    assert!(run(t.path(), &["hook", "--install"]).status.success());
    let event = payload(&json!({"path": "SECRET.rs"}));
    run_with_stdin(t.path(), &["hook", "--global"], &event);
    assert_eq!(activity(&t), json!([]), "the local Claude hook covers it");
    run_with_stdin(t.path(), &["hook", "--maki", "--global"], &event);
    let call = &activity(&t)[0]["entries"][0];
    assert_eq!(
        (&call["tool"], &call["input"]),
        (&json!("edit"), &Value::Null)
    );
}

#[test]
fn printed_plugin_carries_its_scope() {
    let t = TempRepo::new();
    let local = stdout(&run(t.path(), &["hook", "--print-config", "--maki"]));
    let global = stdout(&run(
        t.path(),
        &["hook", "--print-config", "--maki", "--global"],
    ));
    assert!(local.contains("local GLOBAL = false") && local.contains("<project>/.maki"));
    assert!(global.contains("local GLOBAL = true") && global.contains("%APPDATA%"));
    assert!(!local.contains('@') && !global.contains('@'));
    let bad = run(t.path(), &["hook", "--payload-file", "x"]);
    assert_eq!(bad.status.code(), Some(2), "only with --maki");
}
