//! Paths, change sets and the file observations.

use super::*;

fn file(tool: &str, path: &str) -> Entry {
    call(tool, json!({"file_path": path}))
}

#[test]
fn rereads_need_five() {
    let four = run(vec![file("Read", "a.rs"); 4], &[]);
    assert!(of(&four, ObservationKind::Reread).is_empty());
    let five = run(vec![file("Read", "a.rs"); 5], &[]);
    let found = of(&five, ObservationKind::Reread);
    assert_eq!(
        found[0].text,
        "Read was called 5 times with the same range on a.rs"
    );
    assert_eq!(found[0].paths, ["a.rs"]);
}

#[test]
fn backslashes_dots_and_drive_letter_case_name_one_file() {
    let entries = vec![
        file("Read", r"C:\work\repo\src\a.rs"),
        file("Read", "c:/work/repo/./src/x/../a.rs"),
        file("Edit", r"src\a.rs"),
        file("Write", r"\\?\C:\work\repo\src\a.rs"),
        call("NotebookEdit", json!({"notebook_path": "src/a.rs"})),
    ];
    let i = run(entries, &[changed(&[("src/a.rs", Status::Modified)])]);
    let expected = FileStat {
        path: "src/a.rs".into(),
        reads: 2,
        edits: 3,
        changed: Some('M'),
    };
    assert_eq!(i.files, [expected]);
    assert!(of(&i, ObservationKind::OutsideCheckout).is_empty());
}

#[test]
fn name_case_follows_the_platform() {
    let entries = vec![file("Read", r"C:\WORK\Repo\a.rs"), file("Read", "A.rs")];
    let i = run(entries, &[]);
    // Elsewhere `C:\WORK\Repo` is not the checkout `C:\work\repo`.
    assert_eq!(i.files.len(), if cfg!(windows) { 1 } else { 2 });
}

#[test]
fn outside_this_checkout_for_hook_sessions_only() {
    let entries = vec![
        file("Read", r"C:\work\repo-other\b.rs"),
        file("Read", "../sibling/c.rs"),
        file("Write", "C:/work/repo/../d.rs"),
        file("Read", "inside.rs"),
    ];
    let i = run(entries.clone(), &[]);
    let found = of(&i, ObservationKind::OutsideCheckout);
    assert_eq!(found.len(), 1);
    // Case decides the order of names on some platforms.
    let mut paths: Vec<&str> = found[0].paths.iter().map(String::as_str).collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        ["../sibling/c.rs", "C:/work/d.rs", "C:/work/repo-other/b.rs"]
    );
    assert_eq!(found[0].calls, [0, 1, 2]);
    assert_eq!(found[0].text, "3 files outside its checkout (3 calls)");

    let same_folder = ["/tmp/shots/a.png", "/tmp/shots/b.png"].map(|p| file("Read", p));
    let i = run(same_folder.to_vec(), &[]);
    assert_eq!(
        i.observations[0].text,
        "2 files outside its checkout (2 calls), all in /tmp/shots"
    );

    let race = Session {
        source: Source::Race,
        label: "race r1/2".into(),
        ..session(entries)
    };
    let i = analyse(&race, &[], Path::new(ROOT));
    assert!(of(&i, ObservationKind::OutsideCheckout).is_empty());
    assert!(noted(&i, "Outside-checkout check not available"));
}

#[test]
fn race_worktree_paths_join_with_changes() {
    let race = Session {
        source: Source::Race,
        label: "race r1/2".into(),
        ..session(vec![file("Edit", r"C:\Temp\saw-r1-2\src\a.rs")])
    };
    let changes = [changed(&[("src/a.rs", Status::Added)])];
    let i = analyse(&race, &changes, Path::new(ROOT));
    assert_eq!((i.files.len(), i.files[0].edits), (1, 1));
    assert_eq!(i.files[0].changed, Some('A'));
    assert!(of(&i, ObservationKind::ChangedWithoutEdit).is_empty());
    assert!(noted(&i, "could not be checked"));
}

#[test]
fn changed_without_edit_is_reported_only_with_full_coverage() {
    let changes = [changed(&[
        ("edited.rs", Status::Modified),
        ("shell.rs", Status::Deleted),
    ])];
    let entries = vec![file("Edit", "edited.rs"), call("Bash", Value::Null)];
    let i = run(entries.clone(), &changes);
    let found = of(&i, ObservationKind::ChangedWithoutEdit);
    assert_eq!(found[0].paths, ["shell.rs"]);
    let text = &found[0].text;
    assert!(text.contains("shell commands, the user, or other tools"));
    let shell = i.files.iter().find(|f| f.path == "shell.rs").unwrap();
    assert_eq!(shell.changed, Some('D'));

    let mut missing = entries.clone();
    missing.push(call("Write", Value::Null));
    let mut unreadable = session(entries);
    unreadable.unreadable_lines = 1;
    let mut guard = session(Vec::new());
    guard.source = Source::Guard;
    for s in [session(missing), unreadable, guard, session(Vec::new())] {
        let i = analyse(&s, &changes, Path::new(ROOT));
        assert!(of(&i, ObservationKind::ChangedWithoutEdit).is_empty());
        assert!(noted(&i, "could not be checked"));
    }
}

#[test]
fn truncated_input_keeps_its_path() {
    let cut = call(
        "Write",
        json!({"_truncated": true, "_bytes": 99_999, "preview": "{", "file_path": "big.rs"}),
    );
    let i = run(vec![cut], &[changed(&[("big.rs", Status::Added)])]);
    assert_eq!(i.files[0].edits, 1);
    assert!(of(&i, ObservationKind::ChangedWithoutEdit).is_empty());
}

#[test]
fn unknown_change_sets_are_noted() {
    let mut set = changed(&[]);
    set.changes = None;
    let i = run(Vec::new(), &[set]);
    assert!(noted(&i, "not known for 1 of 1 change set(s)"));
}

#[test]
fn sensitive_paths_one_observation_each() {
    let entries = vec![
        file("Read", r"C:\work\repo\config\.env"),
        file("Read", r"D:\keys\server.PEM"),
        file("Read", "environment.rs"),
    ];
    let i = run(entries, &[changed(&[("id_rsa", Status::Added)])]);
    let mut found = of(&i, ObservationKind::Sensitive);
    // The order depends on how the platform compares names.
    found.sort_by_key(|o| o.paths[0].to_lowercase());
    let paths: Vec<&str> = found.iter().map(|o| o.paths[0].as_str()).collect();
    assert_eq!(paths, ["config/.env", "D:/keys/server.PEM", "id_rsa"]);
    assert_eq!(found[0].calls, [0]);
    assert!(found[2].calls.is_empty());
    assert!(found[2].text.contains("changed (A)"));
}

#[test]
fn dependency_and_ci_changes() {
    let changes = [changed(&[
        ("Cargo.toml", Status::Modified),
        ("web/package-lock.json", Status::Modified),
        (".github/workflows/ci.yml", Status::Added),
        ("src/Cargo.toml.rs", Status::Modified),
        ("docs/workflows/a.yml", Status::Modified),
    ])];
    let i = run(Vec::new(), &changes);
    let mut paths: Vec<&str> = of(&i, ObservationKind::ManifestChanged)
        .iter()
        .map(|o| o.paths[0].as_str())
        .collect();
    // The order depends on how the platform compares names.
    paths.sort_unstable();
    assert_eq!(
        paths,
        [
            ".github/workflows/ci.yml",
            "Cargo.toml",
            "web/package-lock.json"
        ]
    );
}
