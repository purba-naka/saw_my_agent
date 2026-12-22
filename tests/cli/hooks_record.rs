use std::path::Path;
use std::process::Command;

use crate::common::TempRepo;
use crate::helpers::{run, run_with_stdin, stdout};
use serde_json::Value;

#[test]
fn hook_routing_ignores_other_repos_partial_local_and_pending_recovery() {
    let t = TempRepo::new();
    let other = TempRepo::new();
    let send = |args: &[&str], v: Value| {
        let out = run_with_stdin(t.path(), args, v.to_string().as_bytes());
        assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
    };
    let event = |name: &str, cwd: &Path| serde_json::json!({"session_id":"route","hook_event_name":name,"cwd":cwd,"tool_name":"Read","tool_use_id":"c1","tool_input":{"file_path":"PRIVATE"}});
    send(&["hook"], event("PreToolUse", other.path()));
    assert!(!t.path().join(".git/saw/activity").exists());
    assert!(!other.path().join(".git/saw/activity").exists());

    let mut local: Value =
        serde_json::from_slice(&run(t.path(), &["hook", "--print-config"]).stdout).unwrap();
    for name in [
        "SessionStart",
        "SessionEnd",
        "SubagentStart",
        "SubagentStop",
        "PreToolUse",
    ] {
        local["hooks"].as_object_mut().unwrap().remove(name);
    }
    t.write(".claude/settings.local.json", local.to_string());
    send(&["hook", "--global"], event("SessionStart", t.path()));
    send(&["hook", "--global"], event("PostToolUse", t.path()));
    let log = String::from_utf8(t.read(".git/saw/activity/route.jsonl")).unwrap();
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(log.contains("SessionStart") && !log.contains("PRIVATE"));

    t.write(".git/saw/activity/quarantine/pending/manifest", "{}");
    send(&["hook"], event("PostToolUse", t.path()));
    assert_eq!(
        String::from_utf8(t.read(".git/saw/activity/route.jsonl")).unwrap(),
        log
    );
}

#[test]
fn hook_policy_limits_new_records_before_export() {
    let t = TempRepo::new();
    let dir = t.path().join(".git/saw");
    std::fs::create_dir_all(&dir).unwrap();
    let payload = serde_json::json!({"session_id":"privacy","hook_event_name":"PostToolUseFailure","tool_name":"Read","tool_input":{"file_path":format!("SECRET-INPUT{}TAIL", "中".repeat(1200))},"error":"SECRET-ERROR","tool_response":"SECRET-OUTPUT","system":"SECRET-INIT"});
    let record = |mode: &str, env: &str| {
        use std::io::Write;
        std::fs::write(dir.join("recording-mode"), mode).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_saw-my-agent"))
            .current_dir(t.path())
            .arg("hook")
            .env("SAW_RECORDING_MODE", env)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    };
    for (mode, limit) in [
        ("off", "full"),
        ("full", "off"),
        ("broken", "full"),
        ("full", "bad"),
    ] {
        record(mode, limit);
    }
    assert!(!dir.join("activity").exists());
    record("metadata\r\n", "full");
    let path = dir.join("activity/privacy.jsonl");
    for output in [
        std::fs::read_to_string(&path).unwrap(),
        stdout(&run(t.path(), &["--json", "activity"])),
        stdout(&run(t.path(), &["activity", "--text", "--expand"])),
    ] {
        assert!(output.contains("Read") && !output.contains("SECRET-"));
    }
    record("full", "preview");
    record("full", "full");
    let raw = std::fs::read_to_string(path).unwrap();
    let entries: Vec<Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["ok"], false);
    assert!(entries[0]["input"].is_null());
    assert!(entries[1]["input"]["preview"].as_str().unwrap().len() <= 2048);
    assert!(!entries[1].to_string().contains("TAIL") && entries[1]["error"].is_null());
    assert_eq!(entries[2]["input"], payload["tool_input"]);
    assert_eq!(entries[2]["error"], "SECRET-ERROR");
    assert!(!raw.contains("SECRET-OUTPUT") && !raw.contains("SECRET-INIT"));
}

#[test]
fn hook_records_tool_calls_silently_even_while_guard_holds_the_lock() {
    let t = TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    assert!(run(t.path(), &["init"]).status.success());
    let _held = saw_my_agent::lock::Lock::acquire(&t.file(".git/saw")).unwrap();
    let payload = br#"{"session_id":"s-1","hook_event_name":"PostToolUse","tool_name":"Bash","tool_input":{"command":"npm test"},"tool_response":{"stdout":"TOP-SECRET-OUTPUT"},"duration_ms":12}"#;
    let out = run_with_stdin(t.path(), &["hook"], payload);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        out.stdout.is_empty() && out.stderr.is_empty(),
        "hook must be silent"
    );
    let failed = br#"{"session_id":"s-1","hook_event_name":"PostToolUseFailure","tool_name":"mcp__github__get_issue","tool_input":{"n":7},"error":"not found"}"#;
    assert_eq!(
        run_with_stdin(t.path(), &["hook"], failed).status.code(),
        Some(0)
    );
    for garbage in [&b"not json"[..], b"", b"{\"session_id\":\"../x\"}"] {
        let out = run_with_stdin(t.path(), &["hook"], garbage);
        assert_eq!(
            out.status.code(),
            Some(0),
            "a broken payload must never fail the agent"
        );
        assert!(out.stdout.is_empty());
    }
    let raw = String::from_utf8(t.read(".git/saw/activity/s-1.jsonl")).unwrap();
    assert!(!raw.contains("TOP-SECRET-OUTPUT"));
    assert_eq!(raw.lines().count(), 2);
    drop(_held);

    let text = stdout(&run(t.path(), &["activity", "--text"]));
    assert!(
        text.contains("hook s-1") && text.contains("2 call(s)"),
        "{text}"
    );
    assert!(
        text.contains("Bash  npm test") && text.contains("1 failed"),
        "{text}"
    );
    assert!(
        !text.contains("\"n\": 7"),
        "inputs hidden unless --expand: {text}"
    );
    let full = stdout(&run(t.path(), &["activity", "--text", "--expand"]));
    assert!(
        full.contains("\"n\": 7") && full.contains("error: not found"),
        "{full}"
    );
    assert!(
        stdout(&run(t.path(), &["activity", "--text", "nope"])).contains("No recorded activity")
    );
    let j: Value =
        serde_json::from_str(&stdout(&run(t.path(), &["--json", "activity", "s-1"]))).unwrap();
    assert_eq!(j[0]["entries"].as_array().unwrap().len(), 2);
}

#[test]
fn hook_reads_oversized_payloads_to_the_end_and_still_records_them() {
    let t = TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let payload = format!(
        r#"{{"session_id":"big","hook_event_name":"PostToolUse","tool_name":"Write","tool_input":{{"content":"{}"}}}}"#,
        "x".repeat(5 * 1024 * 1024)
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_saw-my-agent"))
        .arg("hook")
        .current_dir(t.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    use std::io::Write;
    let mut stdin = child.stdin.take().unwrap();
    // A reader that quits early would make this write fail with a broken pipe.
    stdin
        .write_all(payload.as_bytes())
        .expect("hook must read the whole payload");
    drop(stdin);
    assert_eq!(child.wait().unwrap().code(), Some(0));
    let raw = String::from_utf8(t.read(".git/saw/activity/big.jsonl")).unwrap();
    assert!(
        raw.contains("\"_truncated\":true"),
        "stored with a preview only"
    );
    assert!(
        raw.len() < 8 * 1024,
        "stored line stays small: {}",
        raw.len()
    );
}
