mod attention;
mod changes;
mod insights;
mod tree;

use super::entry_view::{columns, detail_lines, duration, link_children};
use super::runtime::with_terminal_hook;
use super::text::{fit, wrap};
use super::*;
use crate::activity::{Entry, Source};
use crate::error::Error;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::style::Color;
use serde_json::json;

#[test]
fn restores_hook_after_unwind() {
    use std::panic;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    // Panic hooks are process-wide; isolate both the hook and the probe panic.
    const CHILD: &str = "SMA_TUI_HOOK_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tui::tests::restores_hook_after_unwind"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    static CLEANUPS: AtomicUsize = AtomicUsize::new(0);
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    panic::set_hook(Box::new(|_| {
        CALLS.fetch_add(1, SeqCst);
    }));
    let result = panic::catch_unwind(|| {
        with_terminal_hook(
            || {
                CLEANUPS.fetch_add(1, SeqCst);
            },
            || panic!("UI panic"),
        )
    });
    assert!(result.is_err());
    assert_eq!(CLEANUPS.load(SeqCst), 1);
    assert_eq!(CALLS.load(SeqCst), 1);
    let _ = panic::catch_unwind(|| panic!("probe"));
    assert_eq!(CLEANUPS.load(SeqCst), 1);
    assert_eq!(CALLS.load(SeqCst), 2);
}

fn entry(tool: &str, input: serde_json::Value, ok: Option<bool>) -> Entry {
    Entry {
        v: 1,
        ts_ms: 1_700_000_000_000,
        tool: tool.into(),
        input,
        ok,
        duration_ms: Some(1500),
        error: None,
        subagent: false,
        state: None,
        call_id: None,
        agent_id: None,
        agent_type: None,
        guard_id: None,
        ..Entry::default()
    }
}

fn fixture() -> Vec<Session> {
    let mut bad = entry("Bash", json!({"command": "cargo test"}), Some(false));
    bad.error = Some("boom \u{1b}[31mred".into());
    vec![
        Session {
            ended_ms: None,
            lifecycle: vec![],
            source: Source::Hook,
            label: "hook abc".into(),
            started_ms: 1_700_000_000_000,
            entries: vec![
                entry("Read", json!({"file_path": "src/a.rs"}), Some(true)),
                bad,
                entry(
                    "mcp__github__create_issue",
                    json!({"title": "Hi"}),
                    Some(true),
                ),
                entry("Grep", json!({"pattern": "foo"}), None),
            ],
            unreadable_lines: 0,
            log_full: false,
            shared_guard: false,
            not_loaded: false,
        },
        Session {
            ended_ms: None,
            lifecycle: vec![],
            source: Source::Race,
            label: "race r/1".into(),
            started_ms: 1_700_000_100_000,
            entries: vec![entry("Edit", json!({"file_path": "b.rs"}), Some(true))],
            unreadable_lines: 2,
            log_full: false,
            shared_guard: false,
            not_loaded: false,
        },
    ]
}

fn key(c: KeyCode) -> KeyEvent {
    KeyEvent::new(c, KeyModifiers::NONE)
}

fn texts(app: &App) -> Vec<String> {
    app.rows().iter().map(Row::text).collect()
}

fn render(app: &App) -> String {
    let mut t = Terminal::new(TestBackend::new(140, 24)).unwrap();
    t.draw(|f| app.draw(f)).unwrap();
    let buf = t.backend().buffer().clone();
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn default_collapsed_and_expand_by_keys() {
    let mut app = App::new(fixture());
    let t = texts(&app);
    assert_eq!(t.len(), 7); // 2 sessions + insights and 4 entries of the first
    assert!(t[0].starts_with("▾ hook abc"));
    assert!(t[1].contains("▸ Insights"));
    assert!(t[6].starts_with("▸ race r/1"));
    assert!(t[6].contains("unreadable"));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    assert!(app.rows().len() > 7);
    assert!(app.rows().iter().any(|r| r.kind == RowKind::Detail));
    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.rows().len(), 7);
    app.handle_key(key(KeyCode::Char('c')));
    assert_eq!(app.rows().len(), 2);
    app.handle_key(key(KeyCode::Char('e')));
    assert!(app.rows().len() > 7);
}

#[test]
fn filters() {
    let mut app = App::new(fixture());
    app.handle_key(key(KeyCode::Char('/')));
    for c in "GREP".chars() {
        app.handle_key(key(KeyCode::Char(c)));
    }
    app.handle_key(key(KeyCode::Enter));
    let t = texts(&app);
    assert_eq!(t.len(), 2);
    assert!(t[1].contains("Grep"));
    app.handle_key(key(KeyCode::Char('/')));
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.rows().len(), 7);
    app.handle_key(key(KeyCode::Char('m')));
    let t = texts(&app);
    assert_eq!(t.len(), 2);
    assert!(t[1].contains("github") && t[1].contains("create_issue"));
    app.handle_key(key(KeyCode::Char('m')));
    app.handle_key(key(KeyCode::Char('f')));
    let t = texts(&app);
    assert_eq!(t.len(), 2);
    assert!(t[1].contains("✗") && t[1].contains("Bash"));
    assert!(render(&app).contains("[failed only]"));
}

#[test]
fn selection_valid_after_filtering_to_nothing() {
    let mut app = App::new(fixture());
    app.handle_key(key(KeyCode::Char('G')));
    app.handle_key(key(KeyCode::Char('/')));
    for c in "zzzz-nope".chars() {
        app.handle_key(key(KeyCode::Char(c)));
    }
    assert!(app.rows().is_empty());
    assert_eq!(app.selected, 0);
    assert!(render(&app).contains("Nothing matches"));
    app.handle_key(key(KeyCode::Esc));
    assert!(!app.rows().is_empty());
    assert_eq!(app.handle_key(key(KeyCode::Esc)), Action::Quit);
}

#[test]
fn detail_has_pretty_input_and_escaped_controls() {
    let mut app = App::new(fixture());
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down)); // the failed Bash call
    app.handle_key(key(KeyCode::Enter));
    let all = texts(&app).join("\n");
    assert!(all.contains("command: cargo test"));
    assert!(all.contains("status: failed"));
    assert!(all.contains("\\u{1b}[31mred"));
    assert!(!all.contains('\u{1b}'));
}

#[test]
fn truncated_input_is_announced() {
    let e = entry(
        "Write",
        json!({"_truncated": true, "preview": "abc"}),
        Some(true),
    );
    let l = detail_lines(&e, 80).join("\n");
    assert!(l.contains("truncated"));
    assert!(l.contains("preview"));
}

#[test]
fn truncated_input_with_a_kept_field_shows_it_in_the_table() {
    let target = |input| {
        let e = entry("Write", input, Some(true));
        let line = columns(140, Some((&e, false)), std::path::Path::new("repo"), "");
        line.spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<String>()
    };
    let path = std::path::Path::new("repo").join("big.rs");
    let kept = target(json!({"_truncated": true, "_bytes": 9, "file_path": path}));
    assert!(kept.contains("big.rs") && !kept.contains("truncated"));
    let none = target(json!({"_truncated": true, "_bytes": 9, "preview": "abc"}));
    assert!(none.contains("Input truncated · 9 bytes"));
}

#[test]
fn renders_label_tool_and_footer() {
    let out = render(&App::new(fixture()));
    assert!(out.contains("hook abc"));
    assert!(out.contains("Read"));
    assert!(out.contains("q quit"));
    assert!(out.contains("2 sessions"));
}

#[test]
fn empty_state() {
    let out = render(&App::new(Vec::new()));
    assert!(out.contains("No recorded activity yet"));
    assert!(out.contains("hook --install"));
    assert!(out.contains("race"));
}

#[test]
fn running_call_follows_identity_through_completion() {
    let mut sessions = fixture();
    let e = &mut sessions[0].entries[0];
    e.state = Some("running".into());
    e.call_id = Some("a".into());
    e.ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        - 3000;
    assert!(duration(e).unwrap() >= 3000);
    let mut app = App::new(sessions.clone());
    assert!(render(&app).contains("RUNNING"));
    app.select_key(RowKind::Entry, 0, 0);
    app.toggle(true);
    app.filter = "Read".into();
    let mut other = sessions[0].entries[0].clone();
    other.agent_id = Some("other".into());
    sessions[0].entries[0].state = Some("conflict".into());
    sessions[0].entries.insert(0, other);
    sessions.reverse();
    app.refresh(Ok(sessions));
    let row = app.current().unwrap();
    assert_eq!((row.session, row.entry), (1, 1));
    assert!(app.open_entries.contains(&(1, 1)));
    assert_eq!(app.filter, "Read");
    assert!(render(&app).contains("CONFLICT"));
    assert!(app.header().to_string().contains("2 success"));
}

#[test]
fn table_mouse_and_live_refresh() {
    let mut app = App::new(fixture());
    let view = render(&app);
    assert!(view.contains("TIME UTC") && view.contains("DURATION"));
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 5,
        row: app.body.get().y + 2, // below the session and insights rows
        modifiers: KeyModifiers::NONE,
    };
    app.mouse(click);
    assert!(render(&app).contains("file_path: src/a.rs"));
    let mut next = fixture();
    next.reverse();
    app.refresh(Ok(next));
    assert_eq!(app.current().unwrap().session, 1);
    assert!(app.open_entries.contains(&(1, 0)));
    app.refresh(Err(Error::Operational("offline".into())));
    assert!(render(&app).contains("STALE"));
    app.handle_key(key(KeyCode::Tab));
    assert!(app.mcp_only);
    app.handle_key(key(KeyCode::Tab));
    assert!(app.failed_only && !app.mcp_only);
}

#[test]
fn responsive_columns_and_multiline_code() {
    let e = entry(
        "mcp__playwright__browser_run_code",
        json!({"code":"first\nsecond"}),
        Some(true),
    );
    for w in [40, 60, 72, 110] {
        let row = columns(w, Some((&e, false)), std::path::Path::new(""), "");
        assert_eq!(row.width(), w);
        assert!(!row.to_string().contains("first"));
    }
    assert!(detail_lines(&e, 80).iter().any(|l| l == "second"));
    assert_eq!(Line::raw(fit("中文中文", 5)).width(), 5);
}

#[test]
fn details_wrap_at_words_with_an_indent() {
    let mut out = Vec::new();
    wrap("  prompt: alpha beta gamma delta epsilon", 20, &mut out);
    assert!(out.len() > 1);
    for l in &out {
        assert!(Line::raw(l.as_str()).width() <= 20, "{l:?}");
    }
    assert!(out[1..].iter().all(|l| l.starts_with("    ")), "{out:?}");
    let words: Vec<&str> = out.iter().flat_map(|l| l.split_whitespace()).collect();
    assert_eq!(
        words,
        ["prompt:", "alpha", "beta", "gamma", "delta", "epsilon"]
    );
    let mut long = Vec::new();
    wrap(&"x".repeat(50), 12, &mut long);
    assert!(long.iter().all(|l| Line::raw(l.as_str()).width() <= 12));
    assert_eq!(long.concat().replace(' ', ""), "x".repeat(50));
}

#[test]
fn subagents_show_their_kind_and_sessions_their_length() {
    let mut sessions = fixture();
    sessions[0].ended_ms = Some(sessions[0].started_ms + 132_000);
    let e = &mut sessions[0].entries[0];
    e.subagent = true;
    e.agent_id = Some("a1b2c3d4e5".into());
    e.agent_type = Some("general-purpose".into());
    let detail = detail_lines(e, 80);
    assert!(detail.contains(&"subagent: yes · general-purpose · id a1b2c3d4".to_string()));
    let app = App::new(sessions);
    let head = &texts(&app)[0];
    assert!(
        head.contains("1 subagent") && head.contains("ended after 2m12s"),
        "{head}"
    );
    assert!(texts(&app).iter().any(|r| r.contains("↳ Read")));
}

#[test]
fn unknown_ok_shows_question_mark() {
    let app = App::new(fixture());
    let t = texts(&app);
    let grep = t.iter().find(|l| l.contains("Grep")).unwrap();
    assert!(grep.contains(" ? "));
}
