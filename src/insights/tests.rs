use std::path::Path;

use serde_json::{Value, json};

use super::*;
use crate::activity::Entry;
use crate::diff::{Change, Status};

mod caveats;
mod files;
mod maki;
mod render;

const ROOT: &str = r"C:\work\repo";

fn call(tool: &str, input: Value) -> Entry {
    Entry {
        tool: tool.into(),
        input,
        ok: Some(true),
        ..Entry::default()
    }
}

fn failed(tool: &str) -> Entry {
    Entry {
        ok: Some(false),
        ..call(tool, Value::Null)
    }
}

fn session(entries: Vec<Entry>) -> Session {
    Session {
        source: Source::Hook,
        label: "hook test".into(),
        started_ms: 0,
        ended_ms: None,
        lifecycle: Vec::new(),
        entries,
        unreadable_lines: 0,
        log_full: false,
        shared_guard: false,
        not_loaded: false,
    }
}

fn changed(paths: &[(&str, Status)]) -> ChangeSet {
    let changes = paths
        .iter()
        .map(|(path, status)| Change {
            status: *status,
            path: (*path).into(),
            old_mode: String::new(),
            new_mode: String::new(),
            old_oid: String::new(),
            new_oid: String::new(),
        })
        .collect();
    ChangeSet {
        origin: "guard g1".into(),
        from: None,
        to: None,
        before: None,
        changes: Some(changes),
        note: None,
    }
}

fn run(entries: Vec<Entry>, changes: &[ChangeSet]) -> Insights {
    analyse(&session(entries), changes, Path::new(ROOT))
}

fn of(insights: &Insights, kind: ObservationKind) -> Vec<&Observation> {
    insights
        .observations
        .iter()
        .filter(|o| o.kind == kind)
        .collect()
}

fn noted(insights: &Insights, part: &str) -> bool {
    insights.notes.iter().any(|n| n.contains(part))
}

#[test]
fn empty_session() {
    let i = run(Vec::new(), &[]);
    assert_eq!((i.calls, i.with_input), (Some(0), Some(0)));
    assert!(i.tools.is_empty() && i.servers.is_empty() && i.slowest.is_empty());
    assert!(i.files.is_empty() && i.observations.is_empty());
    assert_eq!(i.notes, ["File access by shell commands is not covered."]);
}

#[test]
fn all_unknown_stays_unknown() {
    let unknown = Entry {
        ok: None,
        ..call("Bash", json!({"command": "x"}))
    };
    let i = run(vec![unknown.clone(), unknown], &[]);
    let bash = &i.tools[0];
    assert_eq!((bash.calls, bash.failed, bash.unknown), (2, 0, 2));
    assert_eq!((bash.total_ms, bash.median_ms), (None, None));
    assert!(i.slowest.is_empty());
}

#[test]
fn metadata_only() {
    let entries = vec![call("Read", Value::Null); 6];
    let i = run(entries, &[changed(&[("a.rs", Status::Modified)])]);
    assert_eq!((i.calls, i.with_input), (Some(6), Some(0)));
    assert!(of(&i, ObservationKind::Repeated).is_empty());
    assert!(of(&i, ObservationKind::Reread).is_empty());
    assert!(of(&i, ObservationKind::ChangedWithoutEdit).is_empty());
    assert!(noted(&i, "input recorded for 0 of 6 calls"));
    assert!(noted(&i, "6 file-tool call(s) have no recorded path"));
    assert!(noted(&i, "could not be checked"));
}

#[test]
fn median_total_and_slowest() {
    let timed = |tool: &str, ms: Option<u64>| Entry {
        duration_ms: ms,
        ..call(tool, Value::Null)
    };
    let mut entries: Vec<Entry> = [Some(40), None, Some(10), Some(30), Some(20)]
        .into_iter()
        .map(|ms| timed("Bash", ms))
        .collect();
    entries.extend([5, 9, 100].map(|ms| timed("Read", Some(ms))));
    let i = run(entries, &[]);
    assert_eq!(i.tools[0].name, "Bash");
    assert_eq!(i.tools[0].total_ms, Some(100));
    assert_eq!(i.tools[0].median_ms, Some(25));
    assert_eq!(i.tools[1].median_ms, Some(9));
    assert_eq!(i.slowest, [7, 0, 3, 4, 2]);
}

#[test]
fn tools_and_mcp_servers() {
    let entries = vec![
        call("mcp__git__log", Value::Null),
        failed("mcp__git__show"),
        call("mcp__db__query", Value::Null),
        call("Bash", Value::Null),
    ];
    let i = run(entries, &[]);
    let names: Vec<&str> = i.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        ["Bash", "mcp__db__query", "mcp__git__log", "mcp__git__show"]
    );
    let servers: Vec<_> = i
        .servers
        .iter()
        .map(|s| (s.name.as_str(), s.calls, s.failed))
        .collect();
    assert_eq!(servers, [("git", 2, 1), ("db", 1, 0)]);
}

#[test]
fn identical_calls_need_three() {
    let same = call("Bash", json!({"command": "cargo test"}));
    let two = run(vec![same.clone(); 2], &[]);
    assert!(of(&two, ObservationKind::Repeated).is_empty());
    let three = run(vec![same; 3], &[]);
    let found = of(&three, ObservationKind::Repeated);
    assert_eq!(found[0].text, "Bash ran 3 times with the same input");
    assert_eq!(found[0].calls, [0, 1, 2]);
}

#[test]
fn different_or_truncated_inputs_are_not_identical() {
    let cut = call(
        "Write",
        json!({"_truncated": true, "preview": "x", "file_path": "a"}),
    );
    let mut entries = vec![cut; 3];
    for n in 0..3 {
        entries.push(call("Bash", json!({"command": "ls", "timeout": n})));
    }
    assert!(of(&run(entries, &[]), ObservationKind::Repeated).is_empty());
}

#[test]
fn streaks_need_three_and_unknown_breaks_them() {
    let unknown = Entry {
        ok: None,
        ..failed("Bash")
    };
    let entries = vec![
        failed("Bash"),
        failed("Bash"),
        unknown,
        failed("Bash"),
        failed("Bash"),
        failed("Edit"),
        failed("Bash"),
    ];
    assert!(of(&run(entries, &[]), ObservationKind::FailureStreak).is_empty());
    let i = run(vec![failed("Bash"); 3], &[]);
    let found = of(&i, ObservationKind::FailureStreak);
    assert_eq!(found[0].text, "Bash failed 3 times in a row");
}

#[test]
fn streaks_are_counted_per_agent() {
    let by = |agent: &str, entry: Entry| Entry {
        agent_id: Some(agent.into()),
        ..entry
    };
    let entries = vec![
        failed("Bash"),
        by("a", failed("Bash")),
        failed("Bash"),
        by("a", call("Bash", Value::Null)),
        failed("Bash"),
        by("a", failed("Bash")),
    ];
    let i = run(entries, &[]);
    let found = of(&i, ObservationKind::FailureStreak);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].calls, [0, 2, 4]);
}
