//! The text outline and the serialised form.

use super::*;

#[test]
fn text_lists_observations_first_with_evidence() {
    let bash = Entry {
        ts_ms: 3_661_000,
        ..call("Bash", json!({"command": "echo \u{1b}[31m\nnext"}))
    };
    let s = session(vec![bash; 7]);
    let i = analyse(&s, &[], Path::new(ROOT));
    let text = render_text(&i, &s, false);
    assert!(text.contains("Bash ran 7 times with the same input"));
    assert!(text.contains("01:01:01 Bash echo"));
    assert!(text.contains("… and 2 more"));
    assert!(!text.contains('\u{1b}'));
    let at = |part: &str| text.find(part).expect(part);
    assert!(at("Observations to review") < at("Tools"));
    assert!(at("Tools") < at("Notes"));
    // No duration was recorded, so none is shown as zero.
    assert!(text.contains('—') && !text.contains("0ms"));
    assert!(!text.contains("MCP servers"));
    assert!(render_text(&i, &s, true).contains('\u{1b}'));
}

#[test]
fn text_lists_files_and_servers() {
    let s = session(vec![
        call("mcp__git__log", Value::Null),
        call("Read", json!({"file_path": "a.rs"})),
    ]);
    let i = analyse(&s, &[changed(&[("b.rs", Status::Added)])], Path::new(ROOT));
    let text = render_text(&i, &s, false);
    assert!(text.contains("MCP servers"));
    assert!(text.contains("a.rs"));
    assert!(text.contains("\n          b.rs\n"));
}

#[test]
fn kinds_serialise_in_snake_case() {
    let json = serde_json::to_value(ObservationKind::ChangedWithoutEdit).unwrap();
    assert_eq!(json, "changed_without_edit");
}
