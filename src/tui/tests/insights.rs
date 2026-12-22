//! The `Insights` block: header, evidence, filters, refresh and widths.

use super::*;
use crate::changes::ChangeSet;
use crate::diff::{Change, Status};

fn bash_call(command: &str, id: &str) -> Entry {
    Entry {
        call_id: Some(id.into()),
        ..entry("Bash", json!({ "command": command }), Some(true))
    }
}

/// One hook session with a repeated command (one thing to review).
fn repeated() -> Vec<Session> {
    let mut sessions = fixture();
    sessions.truncate(1);
    sessions[0].entries = (0..3)
        .map(|i| bash_call("cargo test", &format!("c{i}")))
        .collect();
    sessions
}

fn find(app: &App, kind: RowKind) -> Option<usize> {
    app.rows().iter().position(|r| r.kind == kind)
}

fn select(app: &mut App, kind: RowKind) {
    app.selected = find(app, kind).unwrap();
}

fn lines(app: &App, kind: RowKind) -> Vec<String> {
    app.rows()
        .iter()
        .filter(|r| r.kind == kind)
        .map(Row::text)
        .collect()
}

/// Opens the insights block and its first observation.
fn open_evidence(app: &mut App) {
    select(app, RowKind::Insights);
    app.handle_key(key(KeyCode::Enter));
    select(app, RowKind::Observation);
    app.handle_key(key(KeyCode::Enter));
}

#[test]
fn header_counts_observations_and_calls() {
    let app = App::new(repeated());
    let header = &texts(&app)[1];
    assert!(header.contains("▸ Insights  1 to review"), "{header}");
    assert!(header.contains("3 calls (3 with input)"), "{header}");

    let mut quiet = repeated();
    quiet[0].entries.truncate(1);
    quiet[0].entries[0].input = serde_json::Value::Null;
    let header = texts(&App::new(quiet))[1].clone();
    assert!(header.contains("nothing to review"), "{header}");
    assert!(header.contains("1 call (0 with input)"), "{header}");
}

#[test]
fn opens_and_closes_with_static_tables() {
    let mut sessions = repeated();
    let mut mcp = entry("mcp__github__get", json!({}), None);
    mcp.duration_ms = None;
    sessions[0].entries.push(mcp);
    sessions[0]
        .entries
        .push(entry("Read", json!({"file_path": "src/a.rs"}), Some(true)));
    let mut app = App::new(sessions);
    let closed = app.rows().len();
    select(&mut app, RowKind::Insights);
    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Right));
    assert!(texts(&app)[1].contains("▾ Insights"));
    let observations = lines(&app, RowKind::Observation);
    assert!(
        observations[0].contains("Bash ran 3 times"),
        "{observations:?}"
    );
    let table = lines(&app, RowKind::InsightLine).join("\n");
    for want in [
        "Tools",
        "Calls  Failed  Unknown    Total   Median",
        "MCP servers",
        "Files",
        "Reads  Edits",
        "Notes",
        "shell commands",
    ] {
        assert!(table.contains(want), "{want}: {table}");
    }

    // Numbers sit right-aligned under their titles.
    let tables = lines(&app, RowKind::InsightLine);
    let row = |start: &str| {
        let found = tables.iter().find(|l| l.trim_start().starts_with(start));
        found.unwrap().split_whitespace().collect::<Vec<_>>()
    };
    assert_eq!(row("Bash "), ["Bash", "3", "0", "0", "4.5s", "1.5s"]);
    assert_eq!(row("github "), ["github", "1", "0", "1", "—", "—"]);
    assert_eq!(row("src/a.rs"), ["src/a.rs", "1", "0"]);
    assert_eq!(tables.last().unwrap(), "", "blank line before the calls");

    // Enter on a table line does nothing; Left closes the block.
    select(&mut app, RowKind::InsightLine);
    let open = app.rows().len();
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.rows().len(), open);
    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.rows().len(), closed);
    assert_eq!(app.current().unwrap().kind, RowKind::Insights);
    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.current().unwrap().kind, RowKind::Session);

    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Char('c')));
    assert!(app.open_insights.is_empty() && app.open_evidence.is_empty());
}

#[test]
fn evidence_lists_calls_and_left_closes_it() {
    let mut sessions = repeated();
    sessions[0].entries = (0..23)
        .map(|i| bash_call("echo \u{1b}[31m", &format!("c{i}")))
        .collect();
    let mut app = App::new(sessions);
    open_evidence(&mut app);
    let evidence = lines(&app, RowKind::Evidence);
    assert_eq!(evidence.len(), 21, "{evidence:?}");
    assert!(evidence[0].contains("22:13:20 Bash echo"), "{evidence:?}");
    assert!(evidence[20].contains("3 more calls"), "{evidence:?}");
    assert!(texts(&app).iter().all(|l| !l.contains('\u{1b}')));

    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.current().unwrap().kind, RowKind::Observation);
    assert!(lines(&app, RowKind::Evidence).is_empty());
    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.current().unwrap().kind, RowKind::Insights);
}

#[test]
fn filters_hide_insights() {
    let mut app = App::new(repeated());
    open_evidence(&mut app);
    app.handle_key(key(KeyCode::Char('/')));
    app.handle_key(key(KeyCode::Char('c')));
    assert!(app.rows().iter().all(|r| !insight_rows::is_insight(r)));
    assert_eq!(app.current().unwrap().kind, RowKind::Session);
    app.handle_key(key(KeyCode::Esc));
    assert!(find(&app, RowKind::Evidence).is_some(), "still open");
}

#[test]
fn refresh_keeps_state_and_selection_and_recomputes() {
    let mut sessions = repeated();
    let mut app = App::new(sessions.clone());
    open_evidence(&mut app);
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down));
    let line = app.current().unwrap().text();

    // A new failure streak and a later repeat of the same command.
    for i in 3..7 {
        let mut call = bash_call("cargo test", &format!("c{i}"));
        call.ok = Some(i == 3);
        sessions[0].entries.push(call);
    }
    app.refresh(Ok(sessions.clone()));
    assert!(texts(&app)[1].contains("2 to review · 7 calls"));
    let r = app.current().unwrap();
    assert_eq!((r.kind, r.text()), (RowKind::Evidence, line));
    assert_eq!(lines(&app, RowKind::Evidence).len(), 7);

    // The selected observation disappears: fall back to the header.
    sessions[0].entries.truncate(1);
    app.refresh(Ok(sessions));
    assert!(texts(&app)[1].contains("nothing to review · 1 call "));
    assert_eq!(app.current().unwrap().kind, RowKind::Insights);
}

fn sensitive_set() -> ChangeSet {
    ChangeSet {
        origin: "guard g1".into(),
        from: Some("a".repeat(40)),
        to: Some("b".repeat(40)),
        before: Some("c".repeat(40)),
        changes: Some(vec![Change {
            status: Status::Modified,
            path: "deploy.pem".into(),
            old_mode: "100644".into(),
            new_mode: "100644".into(),
            old_oid: "1".repeat(40),
            new_oid: "2".repeat(40),
        }]),
        note: None,
    }
}

fn guard_without_calls() -> App {
    let mut sessions = repeated();
    sessions[0].source = Source::Guard;
    sessions[0].label = "guard g1".into();
    sessions[0].entries.clear();
    App::new(sessions)
}

#[test]
fn guard_session_without_calls_shows_changes_only_insights() {
    let mut app = guard_without_calls();
    assert!(
        find(&app, RowKind::Insights).is_none(),
        "no calls, no changes"
    );

    let cache = |app: &App, set| {
        app.change_cache
            .borrow_mut()
            .insert("guard g1".into(), Rc::new(vec![set]));
    };
    cache(&app, sensitive_set());
    assert!(
        texts(&app)
            .iter()
            .any(|l| l.contains("1 to review · 0 calls"))
    );
    open_evidence(&mut app);
    let evidence = lines(&app, RowKind::Evidence);
    assert!(
        evidence.iter().any(|l| l.ends_with("deploy.pem")),
        "{evidence:?}"
    );
    select(&mut app, RowKind::Evidence);
    let mut next = app.sessions.clone();
    next[0].ended_ms = Some(next[0].started_ms + 1);
    cache(&app, sensitive_set());
    app.refresh(Ok(next));
    assert!(app.current().is_some());

    // New change sets for an unchanged session are picked up too.
    let mut empty = sensitive_set();
    empty.changes = Some(Vec::new());
    cache(&app, empty);
    assert!(find(&app, RowKind::Insights).is_none());
}

#[test]
fn refresh_keeps_the_selected_call_when_only_change_sets_move() {
    let sessions = repeated();
    let mut app = App::new(sessions.clone());
    let running = ChangeSet {
        changes: None,
        note: Some(crate::changes::STILL_RUNNING.into()),
        ..sensitive_set()
    };
    app.change_cache
        .borrow_mut()
        .insert(sessions[0].label.clone(), Rc::new(vec![running]));
    select(&mut app, RowKind::Entry);
    let before = app.current().unwrap().entry;

    // The set is dropped and recomputed, so rows above the call go away.
    app.refresh(Ok(sessions));
    let r = app.current().unwrap();
    assert_eq!((r.kind, r.entry), (RowKind::Entry, before));
}

#[test]
fn an_open_streak_stays_open_when_an_earlier_call_fails_late() {
    let mut sessions = repeated();
    sessions[0].entries = (0..4)
        .map(|i| {
            let mut call = bash_call(&format!("cmd {i}"), &format!("c{i}"));
            // The first one is still running while the others fail.
            call.ok = (i > 0).then_some(false);
            call
        })
        .collect();
    let mut app = App::new(sessions.clone());
    open_evidence(&mut app);
    app.handle_key(key(KeyCode::Down));

    sessions[0].entries[0].ok = Some(false);
    app.refresh(Ok(sessions));
    assert_eq!(lines(&app, RowKind::Evidence).len(), 4);
    assert_eq!(app.current().unwrap().kind, RowKind::Evidence);

    // Still closable.
    app.handle_key(key(KeyCode::Left));
    assert!(app.open_evidence.is_empty());
}

#[test]
fn long_names_keep_their_end_and_stay_aligned() {
    let mut sessions = repeated();
    sessions[0].entries = [
        "mcp__playwright__browser_navigate",
        "mcp__playwright__browser_run_code_unsafe",
    ]
    .map(|tool| entry(tool, json!({}), Some(true)))
    .to_vec();
    let mut app = App::new(sessions);
    select(&mut app, RowKind::Insights);
    app.handle_key(key(KeyCode::Enter));
    for (width, navigate) in [(120, "playwright›browser_navigate "), (50, "_navigate ")] {
        app.width.set(width);
        let tables = lines(&app, RowKind::InsightLine);
        // The first section, between its blank lines.
        let tools: Vec<&String> = tables
            .iter()
            .skip(1)
            .take_while(|l| !l.is_empty())
            .collect();
        assert!(tools.iter().any(|l| l.contains(navigate)), "{tools:?}");
        // Heading and rows end in the same column.
        let ends: Vec<usize> = tools.iter().map(|l| l.chars().count()).collect();
        assert!(ends.windows(2).all(|w| w[0] == w[1]), "{tools:?}");
    }
}

#[test]
fn narrow_widths_do_not_panic() {
    let mut app = App::new(repeated());
    open_evidence(&mut app);
    for width in [1, 5, 8, 20, 40] {
        let mut t = Terminal::new(TestBackend::new(width, 40)).unwrap();
        t.draw(|f| app.draw(f)).unwrap();
        assert!(find(&app, RowKind::Evidence).is_some());
    }
    app.width.set(0);
    assert!(find(&app, RowKind::InsightLine).is_some());
}
