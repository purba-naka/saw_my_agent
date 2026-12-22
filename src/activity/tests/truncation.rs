use std::fs;

use serde_json::{Value, json};

use super::super::*;
use super::entry;

/// Records one call the way a race does and returns the bytes on disk.
/// `Agent` is the tool that keeps every identifying field.
fn persisted(mode: RecordingMode, input: &Value) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.jsonl");
    let mut r = Recorder::create(&path, mode).unwrap();
    r.tool_use("t1", "Agent", input, false, None);
    r.finish();
    fs::read_to_string(path).unwrap()
}

fn persisted_input(mode: RecordingMode, input: &Value) -> Value {
    let raw = persisted(mode, input);
    let line: Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
    line["input"].clone()
}

#[test]
fn large_write_keeps_its_path_and_no_other_field() {
    // Keys serialize sorted, so the preview ends inside `content`.
    let input = json!({
        "content": format!("{}SECRET-CONTENT", "x".repeat(100 * 1024)),
        "file_path": "src/big.rs",
        "old_string": "SECRET-OLD",
        "prompt": "SECRET-PROMPT",
    });
    for mode in [RecordingMode::Full, RecordingMode::Preview] {
        let raw = persisted(mode, &input);
        assert!(!raw.contains("SECRET-"), "{mode:?}");
        let kept = persisted_input(mode, &input);
        assert_eq!(kept["file_path"], "src/big.rs");
        let keys: Vec<&String> = kept.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["_bytes", "_truncated", "file_path", "preview"]);
    }
    assert!(persisted_input(RecordingMode::Metadata, &input).is_null());
    assert!(RecordingMode::Off.input("Write", &input).is_null());
}

#[test]
fn preview_mode_stays_within_its_cap_even_with_heavy_escaping() {
    for filler in ["\u{1}", "\"", "\\", "a", "é"] {
        let mut input = json!({"content": "x".repeat(MAX_INPUT_BYTES)});
        for key in IDENTIFYING_FIELDS {
            input[key] = filler.repeat(5000).into();
        }
        let kept = persisted_input(RecordingMode::Preview, &input);
        assert!(kept.to_string().len() <= 8 * 1024, "{filler:?}");
        for key in IDENTIFYING_FIELDS {
            let escaped = kept[key].to_string().len() - 2;
            assert!((500..=512).contains(&escaped), "{key} {filler:?} {escaped}");
        }
    }
}

#[test]
fn long_command_is_cut_on_a_char_boundary() {
    // The leading byte puts both limits in the middle of a two-byte char.
    let command = format!("a{}", "é".repeat(MAX_INPUT_BYTES));
    let input = json!({"command": command});
    for (mode, len) in [(RecordingMode::Full, 2047), (RecordingMode::Preview, 511)] {
        let kept = persisted_input(mode, &input);
        let cut = kept["command"].as_str().unwrap();
        assert_eq!(cut.len(), len);
        assert!(command.starts_with(cut));
    }
}

#[test]
fn description_is_kept_only_for_agent_launches() {
    let input = json!({"content": "x".repeat(MAX_INPUT_BYTES), "description": "issue body"});
    for (tool, kept) in [
        ("Agent", true),
        ("Task", true),
        ("mcp__linear__create_issue", false),
    ] {
        let capped = cap_input(tool, input.clone());
        assert_eq!(capped.get("description").is_some(), kept, "{tool}");
    }
}

#[test]
fn describe_uses_kept_fields_of_truncated_inputs() {
    let big = |extra: Value| {
        let mut input = extra;
        input["content"] = "x".repeat(MAX_INPUT_BYTES).into();
        cap_input("Write", input)
    };
    let write = entry("Write", big(json!({"file_path": "src/big.rs"})));
    assert_eq!(describe(&write), "src/big.rs");
    let bash = entry("Bash", big(json!({"command": "cat > x"})));
    assert_eq!(describe(&bash), "cat > x");
    let other = entry("SomethingNew", big(json!({"url": "example"})));
    assert_eq!(describe(&other), "example");
    // Non-string values are not identifiers.
    let none = entry("Write", big(json!({"file_path": 7})));
    assert!(describe(&none).contains("_truncated"));
}
