use crate::common::TempRepo;
use crate::helpers::{run, run_with_stdin, stdout};
use serde_json::Value;

#[test]
fn retention_requires_a_current_preview_and_preserves_evidence() {
    let t = TempRepo::new();
    let query = |args: &[&str]| -> Value {
        let out = run(t.path(), args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    assert_eq!(query(&["--json", "activity", "--storage"])["logs"], 0);
    assert!(!t.path().join(".git/saw").exists());
    let data = concat!(
        r#"{"v":2,"event":"SessionStart","session_id":"old","ts_ms":1}"#,
        "\n",
        r#"{"v":2,"event":"SessionEnd","session_id":"old","ts_ms":2}"#,
        "\n"
    );
    t.write(".git/saw/activity/old.jsonl", data);
    t.write(".git/saw/activity/old.owner", "old");
    t.write(".git/saw/activity/foreign.jsonl", data);
    let plan = query(&["--json", "activity", "--prune-days", "30"]);
    assert_eq!(plan["eligible"], serde_json::json!(["old"]));
    assert_eq!(t.read(".git/saw/activity/old.jsonl"), data.as_bytes());
    let token = plan["preview_token"].as_str().unwrap();
    assert!(
        !run(t.path(), &["activity", "--prune-days", "30", "--apply"])
            .status
            .success()
    );
    let applied = query(&[
        "--json",
        "activity",
        "--prune-days",
        "30",
        "--apply",
        "--expected",
        token,
    ]);
    assert_eq!(applied["freed_bytes"], 0);
    assert_eq!(
        t.read(&format!(".git/saw/activity/quarantine/{token}/old.jsonl")),
        data.as_bytes()
    );
    assert_eq!(t.read(".git/saw/activity/foreign.jsonl"), data.as_bytes());
}

#[test]
fn guard_runs_without_hooks_are_listed_once_with_their_changes() {
    let t = TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let exe = env!("CARGO_BIN_EXE_saw-my-agent");
    let out = run(
        t.path(),
        &[
            "guard",
            "--",
            "git",
            "config",
            "--file=made.txt",
            "a.b",
            "c",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = br#"{"session_id":"hooked","hook_event_name":"PostToolUse","tool_name":"Read","tool_use_id":"c1","tool_input":{}}"#;
    let out = run_with_stdin(t.path(), &["guard", "--", exe, "hook"], payload);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let sessions: Value =
        serde_json::from_slice(&run(t.path(), &["--json", "activity"]).stdout).unwrap();
    let labels: Vec<&str> = sessions
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels.len(), 2, "{labels:?}");
    assert!(labels.contains(&"hook hooked"));
    let guard = sessions
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source"] == "guard")
        .unwrap();
    assert_eq!(guard["entries"].as_array().unwrap().len(), 0);
    assert!(guard["label"].as_str().unwrap().starts_with("guard g"));
    let text = stdout(&run(t.path(), &["activity", "--text", "guard"]));
    assert!(
        text.contains("guard g") && !text.contains("hooked"),
        "{text}"
    );
    assert!(!text.contains("made.txt"), "no Git work without --changes");

    let text = stdout(&run(
        t.path(),
        &["activity", "--text", "--changes", "guard"],
    ));
    assert!(
        text.contains("A  made.txt") && text.contains("Undo (preview first)"),
        "{text}"
    );
    assert!(!text.contains("b = c"), "patches only with --expand");
    let text = stdout(&run(
        t.path(),
        &["activity", "--text", "--changes", "--expand", "guard"],
    ));
    assert!(text.contains("+\tb = c"), "{text}");
    let hooked = stdout(&run(
        t.path(),
        &["activity", "--text", "--changes", "hooked"],
    ));
    assert!(
        hooked.contains("Changes (guard g") && hooked.contains("0 file(s)"),
        "{hooked}"
    );

    let json: Value =
        serde_json::from_slice(&run(t.path(), &["--json", "activity", "--changes"]).stdout)
            .unwrap();
    let guard = json
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source"] == "guard")
        .unwrap();
    assert_eq!(guard["changes"][0]["changes"][0]["path"], "made.txt");
    assert!(guard["changes"][0]["note"].is_null());
    let plain: Value =
        serde_json::from_slice(&run(t.path(), &["--json", "activity"]).stdout).unwrap();
    assert!(
        plain[0].get("changes").is_none(),
        "JSON shape unchanged without --changes"
    );
}

#[test]
fn agent_calls_keep_only_the_launched_agent_id_and_status() {
    let t = TempRepo::new();
    let send = |v: Value| {
        let out = run_with_stdin(t.path(), &["hook"], v.to_string().as_bytes());
        assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
    };
    let agent = |event: &str, response: Value| serde_json::json!({"session_id":"tree","hook_event_name":event,"tool_name":"Agent","tool_use_id":"toolu_a","tool_input":{"description":"look","prompt":"PRIVATE-PROMPT"},"tool_response":response});
    t.write(".git/saw/recording-mode", "metadata");
    send(agent("PreToolUse", Value::Null));
    send(
        serde_json::json!({"session_id":"tree","hook_event_name":"SubagentStart","agent_id":"a46bf4c5e4edcc","agent_type":"general-purpose"}),
    );
    send(
        serde_json::json!({"session_id":"tree","hook_event_name":"PostToolUse","tool_name":"Read","tool_use_id":"toolu_r","agent_id":"a46bf4c5e4edcc","agent_type":"general-purpose","tool_input":{"file_path":"x"},"tool_response":"PRIVATE-FILE"}),
    );
    send(agent(
        "PostToolUse",
        serde_json::json!({"status":"completed","agentId":"a46bf4c5e4edcc","content":[{"type":"text","text":"PRIVATE-OUTPUT"}],"totalTokens":12,"resolvedModel":"m"}),
    ));
    let raw = String::from_utf8(t.read(".git/saw/activity/tree.jsonl")).unwrap();
    assert!(!raw.contains("PRIVATE"), "{raw}");
    let s: Value =
        serde_json::from_slice(&run(t.path(), &["--json", "activity", "tree"]).stdout).unwrap();
    let calls = s[0]["entries"].as_array().unwrap();
    let launcher = calls.iter().find(|c| c["tool"] == "Agent").unwrap();
    assert_eq!(launcher["launched_agent"], "a46bf4c5e4edcc");
    assert_eq!(launcher["launch"], "completed");
    assert!(launcher["input"].is_null(), "metadata mode keeps no input");
    let text = stdout(&run(t.path(), &["activity", "--text", "tree"]));
    assert!(text.contains("→ subagent a46bf4c5"), "{text}");

    send(agent(
        "PostToolUse",
        serde_json::json!({"status":"weird","agentId":"../../x"}),
    ));
    let raw = String::from_utf8(t.read(".git/saw/activity/tree.jsonl")).unwrap();
    let last: Value = serde_json::from_str(raw.lines().last().unwrap()).unwrap();
    assert!(
        last.get("launched_agent").is_none() && last.get("launch").is_none(),
        "{last}"
    );
}

#[test]
fn lifecycle_fixture_pairs_calls_and_preserves_legacy_records() {
    let t = TempRepo::new();
    let send = |line: &str| {
        let result = run_with_stdin(t.path(), &["hook"], line.as_bytes());
        assert!(result.status.success() && result.stdout.is_empty() && result.stderr.is_empty());
    };
    let fixture = [
        r#"{"session_id":"life","hook_event_name":"SessionStart","system":"PRIVATE","transcript_path":"PRIVATE"}"#,
        r#"{"session_id":"life","hook_event_name":"SubagentStart","agent_id":"a","agent_type":"Explore"}"#,
        r#"{"session_id":"life","hook_event_name":"PreToolUse","agent_id":"a","tool_use_id":"id_1","tool_name":"Read","tool_input":{"file_path":"a"}}"#,
        r#"{"session_id":"life","hook_event_name":"PostToolUse","agent_id":"a","tool_use_id":"id_1","tool_name":"Read","tool_response":"PRIVATE","duration_ms":21}"#,
        r#"{"session_id":"life","hook_event_name":"SubagentStop","agent_id":"a","last_assistant_message":"PRIVATE"}"#,
        r#"{"session_id":"life","hook_event_name":"PostToolUseFailure","tool_use_id":"id_2","tool_name":"Write","is_interrupt":true}"#,
        r#"{"session_id":"life","hook_event_name":"SessionEnd","reason":"PRIVATE"}"#,
    ];
    let session = || -> Value {
        let out = run(t.path(), &["--json", "activity", "life"]);
        serde_json::from_slice::<Value>(&out.stdout).unwrap()[0].clone()
    };
    for line in &fixture[..3] {
        send(line);
    }
    assert_eq!(session()["entries"][0]["state"], "running");
    send(fixture[3]);
    send(fixture[3]);
    send(fixture[2]);
    send(fixture[4]);
    send(fixture[5]);
    send(
        r#"{"session_id":"life","hook_event_name":"PreToolUse","tool_name":"Edit","tool_use_id":"id_3"}"#,
    );
    send(r#"{"session_id":"life","hook_event_name":"Future","secret":"PRIVATE"}"#);
    send(fixture[6]);
    let s = session();
    assert_eq!(s["entries"].as_array().unwrap().len(), 3);
    assert_eq!(s["entries"][0]["state"], "success");
    assert_eq!(s["entries"][0]["duration_ms"], 21);
    assert_eq!(s["entries"][1]["state"], "interrupted");
    assert_eq!(s["entries"][2]["state"], "unknown");
    assert_eq!(s["lifecycle"].as_array().unwrap().len(), 4);
    assert!(s["ended_ms"].is_number());
    let log = String::from_utf8(t.read(".git/saw/activity/life.jsonl")).unwrap();
    assert!(!log.contains("PRIVATE"));
    assert_eq!(t.read(".git/saw/activity/life.owner"), b"life");
    t.write(
        ".git/saw/activity/life.jsonl",
        format!(
            "{log}{}\n{}\n",
            r#"{"v":1,"ts_ms":10,"tool":"Old","input":{}}"#, r#"{"v":2,"event":"NewKind"}"#
        ),
    );
    assert_eq!(session()["entries"][3]["tool"], "Old");
    assert_eq!(session()["unreadable_lines"], 0);
}

#[test]
fn activity_without_data_explains_how_to_start() {
    let t = TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let out = run(t.path(), &["activity"]);
    assert!(out.status.success());
    assert!(stdout(&out).contains("hook --install"));
}
