//! When the evidence is incomplete, nothing is claimed from it.

use std::fs;

use super::*;

fn file(tool: &str, path: &str) -> Entry {
    call(tool, json!({"file_path": path}))
}

/// A checkout with one linked worktree, as git lays it out on disk.
fn with_linked_worktree() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main");
    fs::create_dir_all(main.join(".git/worktrees/feat")).unwrap();
    (dir, main)
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn paging_and_subagents_are_not_rereads() {
    let paged = (0..6).map(|i| call("Read", json!({"file_path": "a.rs", "offset": i * 100})));
    let by_agents = (0..6).map(|i| Entry {
        agent_id: Some(format!("a{i}")),
        ..file("Read", "b.rs")
    });
    let i = run(paged.chain(by_agents).collect(), &[]);
    assert!(of(&i, ObservationKind::Reread).is_empty());
}

#[test]
fn interrupted_calls_are_not_a_failure_streak() {
    let stopped = Entry {
        state: Some("interrupted".into()),
        ..failed("Bash")
    };
    let i = run(vec![stopped; 3], &[]);
    assert!(of(&i, ObservationKind::FailureStreak).is_empty());
}

#[test]
fn placeholder_env_files_are_not_sensitive() {
    let entries = vec![file("Read", ".env.example"), file("Read", "a/.env.SAMPLE")];
    let i = run(entries, &[]);
    assert!(of(&i, ObservationKind::Sensitive).is_empty());
}

#[test]
fn truncated_inputs_are_noted_as_not_compared() {
    let cut = call("Write", json!({"_truncated": true, "file_path": "a.rs"}));
    let i = run(vec![cut], &[]);
    assert!(noted(&i, "1 call(s) had truncated input"));
}

#[test]
fn full_logs_and_shared_guards_skip_the_edit_check() {
    let changes = [changed(&[("shell.rs", Status::Added)])];
    let base = session(vec![file("Read", "a.rs")]);
    let full = Session {
        log_full: true,
        ..base.clone()
    };
    let shared = Session {
        shared_guard: true,
        ..base
    };
    for (s, why) in [(full, "size limit"), (shared, "same guard")] {
        let i = analyse(&s, &changes, Path::new(ROOT));
        assert!(of(&i, ObservationKind::ChangedWithoutEdit).is_empty());
        assert!(noted(&i, why), "{:?}", i.notes);
    }
}

#[test]
fn paths_are_read_against_the_checkout_the_call_ran_in() {
    let (dir, main) = with_linked_worktree();
    let feat = dir.path().join("feat");
    let edit = Entry {
        root: Some(text(&feat)),
        ..file("Edit", &text(&feat.join("src/a.rs")))
    };
    let changes = [changed(&[("src/a.rs", Status::Modified)])];
    let i = analyse(&session(vec![edit]), &changes, &main);
    assert_eq!((i.files.len(), i.files[0].edits), (1, 1));
    assert!(i.observations.is_empty(), "{:?}", i.observations);
}

#[test]
fn old_logs_from_another_worktree_are_not_accused() {
    let (dir, main) = with_linked_worktree();
    let elsewhere = text(&dir.path().join("feat/src/a.rs"));
    let changes = [changed(&[("src/a.rs", Status::Modified)])];
    let i = analyse(&session(vec![file("Edit", &elsewhere)]), &changes, &main);
    assert!(of(&i, ObservationKind::OutsideCheckout).is_empty());
    assert!(of(&i, ObservationKind::ChangedWithoutEdit).is_empty());
    assert!(noted(&i, "another worktree"), "{:?}", i.notes);
}

/// `link` pointing at the directory `target`; a junction needs no privilege.
fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([link, target])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn a_path_through_a_link_into_the_checkout_is_inside_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    fs::create_dir_all(root.join("src")).unwrap();
    let alias = dir.path().join("alias");
    link_dir(&root, &alias);
    // The file itself need not exist any more.
    let edit = file("Edit", &text(&alias.join("src/gone.rs")));
    let changes = [changed(&[("src/gone.rs", Status::Deleted)])];
    let i = analyse(&session(vec![edit]), &changes, &root);
    assert_eq!((i.files.len(), i.files[0].edits), (1, 1), "{:?}", i.files);
    assert!(i.observations.is_empty(), "{:?}", i.observations);
}

#[test]
fn a_log_that_was_not_loaded_has_unknown_counts() {
    let skipped = Session {
        not_loaded: true,
        unreadable_lines: 1,
        ..session(Vec::new())
    };
    let i = analyse(&skipped, &[], Path::new(ROOT));
    assert_eq!((i.calls, i.with_input), (None, None));
    assert!(noted(&i, "over the read limit"), "{:?}", i.notes);
    assert!(!noted(&i, "could not be read"));
    assert!(render_text(&i, &skipped, false).contains("Insights: calls not loaded"));
}

#[test]
fn race_calls_into_the_real_checkout_are_reported() {
    let race = Session {
        source: Source::Race,
        label: "race r1/2".into(),
        ..session(vec![
            file("Edit", r"C:\Temp\saw-r1-2\src\a.rs"),
            file("Edit", r"C:\work\repo\src\a.rs"),
        ])
    };
    let changes = [changed(&[("src/a.rs", Status::Modified)])];
    let i = analyse(&race, &changes, Path::new(ROOT));
    let found = of(&i, ObservationKind::OutsideCheckout);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].calls, [1]);
    assert!(found[0].text.contains("not in the attempt's worktree"));
    // The worktree's change is not credited to the call that missed it.
    let own = i.files.iter().find(|f| f.path == "src/a.rs").unwrap();
    assert_eq!((own.edits, own.changed), (1, Some('M')));
}

#[test]
fn relative_paths_are_read_from_the_directory_of_the_call() {
    let edit = |path: &str| Entry {
        cwd: Some(format!(r"{ROOT}\sub")),
        ..file("Edit", path)
    };
    let changes = [changed(&[
        ("sub/a.rs", Status::Modified),
        ("x.rs", Status::Modified),
    ])];
    let i = run(vec![edit("a.rs"), edit("../x.rs")], &changes);
    assert_eq!(i.files.len(), 2, "{:?}", i.files);
    assert!(i.observations.is_empty(), "{:?}", i.observations);
}
