//! Maki's tool names and inputs, shaped as observed in E25 and E26.

use super::*;

fn read(path: &str) -> Value {
    json!({"tool": "read", "parameters": {"path": path, "limit": 0}})
}

#[test]
fn edits_are_recognised_alone_and_inside_a_batch() {
    let entries = vec![
        call("read", json!({"path": "notes.txt", "limit": 0})),
        call(
            "edit",
            json!({"path": "notes.txt", "old_string": "a", "new_string": "b"}),
        ),
        call(
            "batch",
            json!({"tool_calls": [
                read("notes.txt"),
                read("notes.txt"),
                {"tool": "functions.write", "path": "made.txt", "content": "hi"},
                {"tool": "grep", "parameters": {"path": "src", "pattern": "x"}},
            ]}),
        ),
        call(
            "insert_lines",
            json!({"path": "lines.rs", "start": 1, "end": 2}),
        ),
    ];
    let changes = [changed(&[
        ("notes.txt", Status::Modified),
        ("made.txt", Status::Added),
        ("lines.rs", Status::Modified),
        ("shell.txt", Status::Added),
    ])];
    let i = run(entries, &changes);
    let uses: Vec<_> = i
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.reads, f.edits))
        .collect();
    assert_eq!(
        uses,
        [
            ("notes.txt", 3, 1),
            ("lines.rs", 0, 1),
            ("made.txt", 0, 1),
            ("shell.txt", 0, 0),
        ]
    );
    let missing = of(&i, ObservationKind::ChangedWithoutEdit);
    assert_eq!(missing[0].paths, ["shell.txt"]);
}

#[test]
fn a_batch_is_not_a_reread_and_counts_once_as_evidence() {
    let batch = call("batch", json!({"tool_calls": [read(".env"), read(".env")]}));
    let i = run(vec![batch; 5], &[]);
    assert!(of(&i, ObservationKind::Reread).is_empty());
    assert_eq!(of(&i, ObservationKind::Sensitive)[0].calls, [0, 1, 2, 3, 4]);
}

#[test]
fn what_is_not_reported_is_not_judged() {
    let changes = [changed(&[("a.rs", Status::Modified)])];
    let cut = json!({"_truncated": true, "_bytes": 99_999, "preview": "{"});
    for (tool, input, why) in [
        ("batch", cut, "no recorded path"),
        ("task", json!({"prompt": "x"}), "subagents and scripts"),
        (
            "batch",
            json!({"tool_calls": [{"tool": "task", "parameters": {"prompt": "x"}}]}),
            "subagents and scripts",
        ),
        (
            "code_execution",
            json!({"code": "x"}),
            "subagents and scripts",
        ),
    ] {
        let i = run(vec![call(tool, input)], &changes);
        assert!(of(&i, ObservationKind::ChangedWithoutEdit).is_empty());
        let reason = i.notes.iter().find(|n| n.contains("could not be checked"));
        assert!(reason.unwrap().contains(why), "{tool}: {:?}", i.notes);
    }
}

#[test]
fn a_batch_reading_several_outside_files_is_one_call() {
    let calls = [read("/tmp/a"), read("/tmp/b"), read("/tmp/c")];
    let i = run(vec![call("batch", json!({"tool_calls": calls}))], &[]);
    let found = of(&i, ObservationKind::OutsideCheckout);
    assert_eq!(found[0].calls, [0]);
    assert_eq!(found[0].paths.len(), 3);
}

#[test]
fn home_paths_are_not_taken_for_relative_ones() {
    let mut entry = call("read", json!({"path": "~/.ssh/config"}));
    entry.cwd = Some(ROOT.into());
    let i = run(vec![entry], &[]);
    assert_eq!(of(&i, ObservationKind::OutsideCheckout).len(), 1);
}
