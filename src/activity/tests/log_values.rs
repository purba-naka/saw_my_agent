use std::fs;

use serde_json::{Value, json};

use super::*;

fn hook_line(extra: Value) -> String {
    let mut v = json!({"v": 2, "session_id": "s", "ts_ms": 1});
    v.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    v.to_string() + "\n"
}

/// V03-04: values read back from a log are re-validated, and the outline
/// never slices inside a character or prints raw controls.
#[test]
fn hostile_log_values_are_dropped_and_rendering_does_not_panic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let call = |extra: Value| {
        let mut v = json!({"event": "PostToolUse", "tool": "Agent", "input": null, "state": "success", "ok": true});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        hook_line(v)
    };
    let text = [
        call(json!({"call_id": "c1", "launched_agent": "a\u{e9}\u{e9}\u{e9}\u{e9}", "launch": "weird"})),
        call(json!({"call_id": "c2", "launched_agent": "x\u{1b}[2Jy", "parent_call": "p\u{1b}", "agent_id": "a\u{1b}", "agent_type": "t\u{1b}[31m", "guard_id": "g\u{1b}"})),
        call(json!({"call_id": "c\u{1b}3", "launched_agent": "ok_agent", "launch": "async_launched"})),
        hook_line(
            json!({"event": "SubagentStart", "agent_id": "a\u{1b}", "agent_type": "k\u{1b}", "guard_id": "g\u{e9}"}),
        ),
    ]
    .concat();
    fs::write(&path, text).unwrap();
    let log = read_log(&path, Some("s"), READ_LIMIT).unwrap();
    assert_eq!(log.entries.len(), 3);
    let (a, b, c) = (&log.entries[0], &log.entries[1], &log.entries[2]);
    assert_eq!(
        (a.launched_agent.as_deref(), a.launch.as_deref()),
        (None, None)
    );
    assert_eq!(
        (
            &b.launched_agent,
            &b.parent_call,
            &b.agent_id,
            &b.agent_type,
            &b.guard_id
        ),
        (&None, &None, &None, &None, &None)
    );
    assert_eq!(c.call_id, None);
    assert_eq!(c.launch.as_deref(), Some("async_launched"));
    let mark = &log.lifecycle[0];
    assert_eq!(
        (&mark.agent_id, &mark.agent_type, &mark.guard_id),
        (&None, &None, &None)
    );

    // Values that bypass `read_log` (e.g. built by another caller).
    let mut e = entry("Agent", Value::Null);
    e.launched_agent = Some("a\u{e9}\u{e9}\u{e9}\u{e9}".into());
    let mut evil = entry("Agent", Value::Null);
    evil.launched_agent = Some("\u{1b}[2J\u{1b}]0;x\u{7}".into());
    evil.agent_type = Some("\u{1b}[31m".into());
    let s = Session {
        source: Source::Hook,
        label: "hook \u{1b}[2J".into(),
        started_ms: 1,
        ended_ms: None,
        lifecycle: vec![],
        entries: vec![e, evil],
        unreadable_lines: 0,
        log_full: false,
        shared_guard: false,
        not_loaded: false,
    };
    let out = render_text(&[s], true, false);
    assert!(out.contains("subagent a\u{e9}\u{e9}\u{e9}\u{e9}"), "{out}");
    assert!(!out.contains('\u{1b}') && !out.contains('\u{7}'), "{out:?}");
}

/// V03-05 and V03-09: a guard named by any hook log is not listed as a
/// guard-only run, whatever the filter; manifests are not read to list.
#[test]
fn guards_named_by_unloaded_hook_logs_stay_hidden() {
    let t = crate::race::common::TempRepo::new();
    t.write("base.txt", "x");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let run = |file: &str| {
        let cmd: Vec<String> = ["git", "config", &format!("--file={file}"), "a.b", "c"]
            .map(String::from)
            .to_vec();
        crate::guard::run(&repo, t.path(), &cmd).unwrap().guard_id
    };
    let linked = run("one.txt");
    let alone = run("two.txt");
    let dir = activity_dir(&repo);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("s1.jsonl"),
        hook_line(json!({"session_id": "s1", "event": "PostToolUse", "tool": "Read", "input": {"guard_id": alone}, "guard_id": linked})),
    )
    .unwrap();
    let guards = |filter| -> Vec<String> {
        discover_matching(&repo, filter)
            .unwrap()
            .into_iter()
            .filter(|s| s.source == Source::Guard)
            .map(|s| s.label)
            .collect()
    };
    let expected = vec![format!("guard {alone}")];
    assert_eq!(guards(None), expected);
    assert_eq!(
        guards(Some("guard")),
        expected,
        "a filtered-out hook log still claims its guard; a guard ID inside an input does not"
    );
    assert_eq!(guards(Some(&linked)), Vec::<String>::new());

    fs::write(
        repo.saw_dir()
            .join("guards")
            .join(&alone)
            .join("guard.json"),
        "{broken",
    )
    .unwrap();
    let listed = discover_matching(&repo, Some("guard")).unwrap();
    assert_eq!(
        listed[0].unreadable_lines, 0,
        "manifests are explained by changes::for_session"
    );
}

/// V03-11: only a stop whose raw type was missing or empty, with no start,
/// is Claude Code's internal agent; a rejected type is still a subagent.
#[test]
fn rejected_agent_types_do_not_make_a_stop_internal() {
    let t = crate::race::common::TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    let send = |payload: Value| {
        let mut v = json!({"session_id": "s"});
        v.as_object_mut()
            .unwrap()
            .extend(payload.as_object().unwrap().clone());
        record_hook(v.to_string().as_bytes(), t.path()).unwrap();
    };
    send(json!({"hook_event_name": "SessionStart"}));
    send(json!({"hook_event_name": "SubagentStop", "agent_id": "empty", "agent_type": ""}));
    send(json!({"hook_event_name": "SubagentStop", "agent_id": "missing"}));
    send(
        json!({"hook_event_name": "SubagentStop", "agent_id": "rejected", "agent_type": "two words"}),
    );
    let stops: Vec<_> = discover(&repo).unwrap()[0]
        .lifecycle
        .iter()
        .filter(|m| m.event == "SubagentStop")
        .map(|m| (m.agent_id.clone().unwrap(), m.agent_type.clone()))
        .collect();
    assert_eq!(stops, [("rejected".to_string(), None)]);

    // A dropped internal stop must not hide a later real stop of that ID.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let text = [
        json!({"event": "SubagentStop", "agent_id": "a1"}),
        json!({"event": "SubagentStart", "agent_id": "a1", "agent_type": "Explore"}),
        json!({"event": "SubagentStop", "agent_id": "a1", "agent_type": "Explore", "untyped": false}),
        json!({"event": "SubagentStop", "agent_id": "a1", "agent_type": "Explore", "untyped": false}),
    ]
    .into_iter()
    .map(hook_line)
    .collect::<String>();
    fs::write(&path, text).unwrap();
    let log = read_log(&path, Some("s"), READ_LIMIT).unwrap();
    let events: Vec<_> = log.lifecycle.iter().map(|m| m.event.as_str()).collect();
    assert_eq!(events, ["SubagentStart", "SubagentStop"]);
}
