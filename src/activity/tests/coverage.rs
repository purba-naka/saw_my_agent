//! What discovery and the hook note about how complete a session is.

use std::fs;

use serde_json::json;

use super::super::*;
use crate::race::common::TempRepo;
use crate::store::Repo;

#[test]
fn hook_records_the_checkout_only_beside_an_input() {
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    let call = br#"{"session_id":"a","hook_event_name":"PostToolUse","tool_name":"Read","tool_input":{"file_path":"x"}}"#;
    record_hook(call, t.path()).unwrap();
    let root = repo.root().to_string_lossy();
    let entry = &discover(&repo).unwrap()[0].entries[0];
    assert_eq!(entry.root.as_deref(), Some(root.as_ref()));

    fs::write(repo.saw_dir().join("recording-mode"), "metadata").unwrap();
    let other = br#"{"session_id":"b","hook_event_name":"PostToolUse","tool_name":"Read","tool_input":{"file_path":"x"}}"#;
    record_hook(other, t.path()).unwrap();
    let sessions = discover(&repo).unwrap();
    let meta = sessions.iter().find(|s| s.label == "hook b").unwrap();
    assert_eq!(meta.entries[0].root, None);
}

#[test]
fn sessions_under_one_guard_are_marked_even_when_filtered_out() {
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    let dir = activity_dir(&repo);
    fs::create_dir_all(&dir).unwrap();
    let line = |id: &str, guard: &str| {
        format!(
            r#"{{"v":2,"event":"PostToolUse","session_id":"{id}","ts_ms":1,"tool":"Read","input":null,"guard_id":"{guard}"}}"#
        )
    };
    for (id, guard) in [("a", "g1"), ("b", "g1"), ("c", "g2")] {
        fs::write(dir.join(format!("{id}.jsonl")), line(id, guard)).unwrap();
    }
    let shared = |filter: Option<&str>, label: &str| {
        let sessions = discover_matching(&repo, filter).unwrap();
        let found = sessions.iter().find(|s| s.label == label).unwrap();
        found.shared_guard
    };
    assert!(shared(None, "hook a"));
    assert!(shared(Some("hook a"), "hook a"));
    assert!(!shared(None, "hook c"));
}

#[test]
fn hook_records_the_directory_only_for_relative_paths() {
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    fs::create_dir(t.path().join("sub")).unwrap();
    let cwd = t.path().join("sub");
    let batch = json!({"tool_calls": [{"tool": "edit", "parameters": {"path": "a.rs"}}]});
    for (id, tool, input) in [
        ("rel", "Read", json!({"file_path": "a.rs"})),
        ("maki", "edit", json!({"path": "a.rs"})),
        ("batch", "batch", batch),
        ("abs", "Read", json!({"file_path": cwd.join("a.rs")})),
    ] {
        let payload = json!({
            "session_id": id,
            "cwd": cwd,
            "hook_event_name": "PostToolUse",
            "tool_name": tool,
            "tool_input": input,
        });
        record_hook(payload.to_string().as_bytes(), t.path()).unwrap();
    }
    let sessions = discover(&repo).unwrap();
    let cwd_of = |label: &str| {
        let found = sessions.iter().find(|s| s.label == label).unwrap();
        found.entries[0].cwd.clone()
    };
    for label in ["hook rel", "hook maki", "hook batch"] {
        assert_eq!(cwd_of(label), Some(cwd.to_string_lossy().into_owned()));
    }
    assert_eq!(cwd_of("hook abs"), None);
}

#[test]
fn a_log_over_the_read_limit_is_marked_not_loaded() {
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    let dir = activity_dir(&repo);
    fs::create_dir_all(&dir).unwrap();
    let over = fs::File::create(dir.join("big.jsonl")).unwrap();
    over.set_len(MAX_FILE_BYTES + 128 * 1024).unwrap();
    let sessions = discover(&repo).unwrap();
    assert!(sessions[0].not_loaded);
    assert!(render_text(&sessions, false, false).contains("calls not loaded"));
}
