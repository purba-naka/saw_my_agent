//! Change rows: files, patches, their caches and refresh behaviour.

use super::*;
use crate::changes::{self, ChangeSet};
use crate::diff::Change;

fn change(path: &str, status: crate::diff::Status) -> Change {
    Change {
        status,
        path: path.into(),
        old_mode: "100644".into(),
        new_mode: "100644".into(),
        old_oid: "1".repeat(40),
        new_oid: "2".repeat(40),
    }
}

fn known_set(origin: &str) -> ChangeSet {
    use crate::diff::Status;
    ChangeSet {
        origin: origin.into(),
        from: Some("a".repeat(40)),
        to: Some("b".repeat(40)),
        before: Some("c".repeat(40)),
        changes: Some(vec![
            change("src/new.rs", Status::Added),
            change("old.rs", Status::Modified),
        ]),
        note: None,
    }
}

fn with_changes(sets: Vec<ChangeSet>) -> App {
    let app = App::new(fixture());
    let label = app.sessions[0].label.clone();
    app.change_cache.borrow_mut().insert(label, Rc::new(sets));
    app.patch_cache.borrow_mut().insert(
        ("a".repeat(40), "b".repeat(40), "src/new.rs".into()),
        "diff --git a/src/new.rs b/src/new.rs\n@@ -0,0 +1 @@\n+hello\n".into(),
    );
    app
}

#[test]
fn changes_open_to_files_and_patches() {
    let mut app = with_changes(vec![known_set("guard g1")]);
    let t = texts(&app);
    assert!(
        t[1].contains("Changes") && t[1].contains("2 files"),
        "{t:?}"
    );
    assert!(
        t[1].contains("+1 ~1 -0") && t[1].contains("guard g1"),
        "{t:?}"
    );
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    let t = texts(&app);
    assert!(
        t[2].contains("Whole working tree"),
        "guard scope is stated: {t:?}"
    );
    assert!(
        t[3].contains("A  src/new.rs") && t[4].contains("M  old.rs"),
        "{t:?}"
    );
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    let rows = app.rows();
    let patch: Vec<_> = rows
        .iter()
        .filter(|r| r.kind == RowKind::Patch && r.file == 0)
        .collect();
    assert_eq!(patch.len(), 3);
    assert!(patch[2].text().contains("+hello"));
    assert_eq!(patch[2].line.spans[1].style.fg, Some(Color::Green));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Left));
    assert_eq!(
        app.current().unwrap().kind,
        RowKind::File,
        "Left on a patch returns to its file"
    );
    assert!(
        !app.rows()
            .iter()
            .any(|r| r.kind == RowKind::Patch && r.file == 0)
    );
    app.handle_key(key(KeyCode::Char('c')));
    assert!(app.open_sets.is_empty() && app.open_files.is_empty());
}

#[test]
fn unknown_changes_explain_why_and_filters_hide_them() {
    let unknown = ChangeSet {
        origin: "none".into(),
        from: None,
        to: None,
        before: None,
        changes: None,
        note: Some("Not recorded: this session did not run under `saw-my-agent guard`.".into()),
    };
    let mut app = with_changes(vec![unknown]);
    let before = app.rows().len();
    assert!(texts(&app)[1].contains("Not recorded"));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.rows().len(), before, "nothing to open");
    app.handle_key(key(KeyCode::Char('m')));
    assert!(!app.rows().iter().any(|r| r.kind == RowKind::Changes));
}

#[test]
fn refresh_keeps_open_changes_and_forgets_running_guards() {
    let mut app = with_changes(vec![known_set("guard g1")]);
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down));
    let mut next = fixture();
    next.reverse();
    app.refresh(Ok(next));
    let r = app.current().unwrap();
    assert_eq!(
        (r.kind, r.file),
        (RowKind::File, 0),
        "selection follows the file"
    );
    assert!(app.rows().iter().any(|r| r.kind == RowKind::File));

    let label = app.sessions[r.session].label.clone();
    let mut running = known_set("guard g1");
    running.changes = None;
    running.note = Some(changes::STILL_RUNNING.into());
    app.change_cache
        .borrow_mut()
        .insert(label.clone(), Rc::new(vec![running]));
    app.refresh(Ok(app.sessions.clone()));
    assert!(
        !app.change_cache.borrow().contains_key(&label),
        "recomputed once the guard ends"
    );
}

fn guard_session(label: &str) -> Session {
    Session {
        ended_ms: None,
        lifecycle: vec![],
        source: Source::Guard,
        label: label.into(),
        started_ms: 1_700_000_200_000,
        entries: vec![],
        unreadable_lines: 0,
        log_full: false,
        shared_guard: false,
        not_loaded: false,
    }
}

fn unknown_set(origin: &str, note: &str) -> ChangeSet {
    ChangeSet {
        origin: origin.into(),
        from: None,
        to: None,
        before: None,
        changes: None,
        note: Some(note.into()),
    }
}

/// V03-01: change rows of a session without calls carry `entry: 0`,
/// which used to index an empty entry list on refresh.
#[test]
fn refresh_on_change_row_of_session_without_calls_does_not_panic() {
    let mut sessions = fixture();
    sessions.insert(0, guard_session("guard g1"));
    let mut app = App::new(sessions.clone());
    app.change_cache
        .borrow_mut()
        .insert("guard g1".into(), Rc::new(vec![known_set("guard g1")]));
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.current().unwrap().kind, RowKind::Changes);
    let mut next = sessions;
    next[1]
        .entries
        .push(entry("Write", json!({"file_path": "c.rs"}), Some(true)));
    next.reverse();
    app.refresh(Ok(next));
    let r = app.current().unwrap();
    assert_eq!(r.kind, RowKind::Changes);
    assert_eq!(app.sessions[r.session].label, "guard g1");
}

/// V03-06: an unknown guard or race set is recomputed on every tick
/// while shown, even if its session did not change.
#[test]
fn unknown_guard_sets_are_recomputed_each_tick() {
    let mut app = with_changes(vec![unknown_set("guard g1", "After snapshot not found.")]);
    app.refresh(Ok(app.sessions.clone()));
    assert!(!app.change_cache.borrow().contains_key("hook abc"));

    let none = unknown_set("none", "Not recorded.");
    app.change_cache
        .borrow_mut()
        .insert("hook abc".into(), Rc::new(vec![none]));
    app.refresh(Ok(app.sessions.clone()));
    assert!(
        app.change_cache.borrow().contains_key("hook abc"),
        "a session without a guard stays cached until it changes"
    );
}

/// V03-06: `refresh` builds rows on the old sessions after forgetting
/// sets; that must not leave the old session's sets in the cache.
#[test]
fn refresh_does_not_recache_sets_of_the_old_session() {
    let t = crate::race::common::TempRepo::new();
    let mut app = App::new(fixture());
    app.repo = Some(Repo::open(t.path()).unwrap());
    assert_eq!(app.sets_for(0)[0].origin, "none");
    let mut next = fixture();
    next[0].entries[0].guard_id = Some("g1".into());
    app.refresh(Ok(next));
    assert_eq!(app.sets_for(0)[0].origin, "guard g1");
}

#[test]
fn only_successful_patches_are_cached() {
    let t = crate::race::common::TempRepo::new();
    let mut app = App::new(fixture());
    app.repo = Some(Repo::open(t.path()).unwrap());
    let mut unknown = known_set("guard g1");
    unknown.from = None;
    let file = change("a.rs", crate::diff::Status::Modified);
    assert!(app.patch_for(&unknown, &file).contains("not known"));
    assert!(app.patch_cache.borrow().is_empty());
    assert_eq!(app.patch_errors.borrow().len(), 1);
    app.refresh(Ok(app.sessions.clone()));
    assert!(app.patch_errors.borrow().is_empty(), "retried after a tick");

    let mut sub = file.clone();
    sub.new_mode = "160000".into();
    assert!(
        app.patch_for(&known_set("guard g1"), &sub)
            .contains("Submodule")
    );
    assert_eq!(app.patch_cache.borrow().len(), 1);
}

#[test]
fn refresh_keeps_the_selected_patch_line() {
    let mut app = with_changes(vec![known_set("guard g1")]);
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    for _ in 0..3 {
        app.handle_key(key(KeyCode::Down));
    }
    assert!(app.current().unwrap().text().contains("+hello"));
    let mut next = fixture();
    next.reverse();
    app.refresh(Ok(next));
    let r = app.current().unwrap();
    assert_eq!(r.kind, RowKind::Patch);
    assert!(r.text().contains("+hello"), "{:?}", r.text());
}

#[test]
fn filter_on_a_change_row_selects_its_session() {
    let mut app = with_changes(vec![known_set("guard g1")]);
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.current().unwrap().kind, RowKind::Changes);
    app.handle_key(key(KeyCode::Char('m')));
    let r = app.current().unwrap();
    assert_eq!((r.kind, r.session), (RowKind::Session, 0));
}
