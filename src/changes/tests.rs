use super::*;
use crate::activity::Entry;
use crate::race::common::TempRepo;

fn hook_session(guards: &[Option<&str>]) -> Session {
    Session {
        source: Source::Hook,
        label: "hook s".into(),
        started_ms: 1,
        ended_ms: None,
        lifecycle: Vec::new(),
        entries: guards
            .iter()
            .enumerate()
            .map(|(i, g)| Entry {
                ts_ms: i as u64 + 1,
                tool: "Read".into(),
                guard_id: g.map(str::to_owned),
                ..Entry::default()
            })
            .collect(),
        unreadable_lines: 0,
        log_full: false,
        shared_guard: false,
        not_loaded: false,
    }
}

fn guarded(t: &TempRepo, repo: &Repo, file: &str) -> String {
    let cmd: Vec<String> = ["git", "config", &format!("--file={file}"), "a.b", "c"]
        .map(String::from)
        .to_vec();
    crate::guard::run(repo, t.path(), &cmd).unwrap().guard_id
}

#[test]
fn guard_sessions_resolve_to_their_snapshots() {
    let t = TempRepo::new();
    t.write("base.txt", "x");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let first = guarded(&t, &repo, "one.txt");
    let second = guarded(&t, &repo, "two.txt");
    let snaps = crate::snapshot::list(&repo).unwrap();

    let sets = for_session(
        &repo,
        &hook_session(&[Some(&first), None, Some(&second), Some(&first)]),
        &snaps,
    );
    assert_eq!(sets.len(), 2, "one set per guard, in order");
    let paths = |s: &ChangeSet| -> Vec<String> {
        s.changes
            .as_ref()
            .unwrap()
            .iter()
            .map(|c| c.path.clone())
            .collect()
    };
    assert_eq!(paths(&sets[0]), ["one.txt"]);
    assert_eq!(paths(&sets[1]), ["two.txt"]);
    assert!(sets[0].before.is_some() && sets[0].note.is_none());

    let none = for_session(&repo, &hook_session(&[None]), &snaps);
    assert!(none[0].changes.is_none() && none[0].note.as_deref().unwrap().contains("Not recorded"));
    let missing = for_session(&repo, &hook_session(&[Some("g1")]), &snaps);
    assert!(missing[0].note.as_deref().unwrap().contains("missing"));

    let patch = file_patch(&repo, &sets[0], &sets[0].changes.as_ref().unwrap()[0]).unwrap();
    assert!(
        patch.contains("one.txt") && patch.contains("+\tb = c"),
        "{patch}"
    );
}

#[test]
fn foreign_or_unfinished_guard_records_are_not_trusted() {
    let t = TempRepo::new();
    t.write("base.txt", "x");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let id = guarded(&t, &repo, "one.txt");
    let snaps = crate::snapshot::list(&repo).unwrap();
    let manifest = repo.saw_dir().join("guards").join(&id).join("guard.json");
    let record = crate::guard::guard_record(&repo, &id).unwrap();
    let head = repo.git().head_commit().unwrap().unwrap();

    std::fs::write(
        &manifest,
        serde_json::json!({"guard_id": id, "before": head, "after": record.after}).to_string(),
    )
    .unwrap();
    let foreign = for_session(&repo, &hook_session(&[Some(&id)]), &snaps);
    assert!(
        foreign[0].changes.is_none(),
        "a non-snapshot commit is never diffed"
    );

    std::fs::write(
        &manifest,
        serde_json::json!({"guard_id": id, "before": record.before, "after": null}).to_string(),
    )
    .unwrap();
    let open = for_session(&repo, &hook_session(&[Some(&id)]), &snaps);
    assert!(open[0].note.as_deref().unwrap().contains("did not finish"));
    assert_eq!(open[0].before.as_deref(), Some(record.before.as_str()));
}

#[test]
fn race_attempts_use_their_evidence_refs() {
    let t = TempRepo::new();
    t.write("base.txt", "x");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    crate::race::execute(
        &repo,
        &["mock:pass".to_string(), "mock:fail".to_string()],
        "p",
        None,
        None,
        None,
        None,
    )
    .unwrap();
    let id = crate::race::list(&repo).unwrap()[0].id.clone();
    let session = Session {
        source: Source::Race,
        label: format!("race {id}/1"),
        ..hook_session(&[])
    };
    let sets = for_session(&repo, &session, &[]);
    let paths: Vec<_> = sets[0]
        .changes
        .as_ref()
        .unwrap()
        .iter()
        .map(|c| c.path.as_str())
        .collect();
    assert_eq!(paths, ["mock-result.txt"]);

    let head = repo.git().head_commit().unwrap().unwrap();
    repo.git()
        .run(&["update-ref", &format!("refs/saw/runs/{id}/1"), &head])
        .unwrap();
    let tampered = for_session(&repo, &session, &[]);
    assert!(tampered[0].changes.is_none());
    assert!(
        tampered[0].note.as_deref().unwrap().contains("evidence"),
        "{tampered:?}"
    );
    let missing = Session {
        label: format!("race {id}/9"),
        ..session
    };
    assert!(for_session(&repo, &missing, &[])[0].changes.is_none());
}

#[test]
fn patches_use_literal_paths_and_skip_large_blobs() {
    let t = TempRepo::new();
    t.write("base.txt", "x");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let a = crate::snapshot::create(&repo, None).unwrap().snapshot;
    t.write("-a[1].txt", "literal\n");
    t.write("-a1.txt", "glob would match me\n");
    t.write("big.txt", "y".repeat(600 * 1024));
    let b = crate::snapshot::create(&repo, None).unwrap().snapshot;
    let changes = diff::diff_trees(repo.git(), &a.tree, &b.tree).unwrap();
    let set = ChangeSet {
        origin: "test".into(),
        from: Some(a.tree.clone()),
        to: Some(b.tree.clone()),
        before: None,
        changes: Some(changes.clone()),
        note: None,
    };
    let pick = |p: &str| changes.iter().find(|c| c.path == p).unwrap();
    let literal = file_patch(&repo, &set, pick("-a[1].txt")).unwrap();
    assert!(
        literal.contains("+literal") && !literal.contains("glob would match"),
        "{literal}"
    );
    let big = file_patch(&repo, &set, pick("big.txt")).unwrap();
    assert!(big.starts_with("File too large"), "{big}");
}

fn set_between(repo: &Repo, a: &Snapshot, b: &Snapshot) -> ChangeSet {
    known(repo, "test".into(), &a.tree, &b.tree, None)
}

#[test]
fn swapped_or_foreign_manifests_are_unknown_with_a_note() {
    let t = TempRepo::new();
    t.write("base.txt", "x");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let id = guarded(&t, &repo, "one.txt");
    let record = crate::guard::guard_record(&repo, &id).unwrap();
    let manifest = repo.saw_dir().join("guards").join(&id).join("guard.json");
    let write = |before: &str, after: Option<&str>| {
        let json = serde_json::json!({"guard_id": id, "before": before, "after": after});
        std::fs::write(&manifest, json.to_string()).unwrap();
    };
    let after = record.after.clone().unwrap();
    let session = hook_session(&[Some(&id)]);

    write(&after, Some(&record.before));
    let snaps = crate::snapshot::list(&repo).unwrap();
    let swapped = &for_session(&repo, &session, &snaps)[0];
    assert!(swapped.changes.is_none() && swapped.before.is_none());
    assert!(swapped.note.as_deref().unwrap().contains("not trusted"));

    // A real before snapshot, but an after from another guard.
    t.write("base.txt", "y");
    let other = guarded(&t, &repo, "two.txt");
    let other_after = crate::guard::guard_record(&repo, &other).unwrap().after;
    write(&record.before, other_after.as_deref());
    let snaps = crate::snapshot::list(&repo).unwrap();
    let foreign = &for_session(&repo, &session, &snaps)[0];
    assert!(foreign.changes.is_none());
    assert!(foreign.note.as_deref().unwrap().contains("not trusted"));

    // An unfinished record must still point at a guard before snapshot.
    t.write("base.txt", "z");
    let manual = crate::snapshot::create(&repo, None).unwrap().snapshot;
    write(&manual.id, None);
    let snaps = crate::snapshot::list(&repo).unwrap();
    let open = &for_session(&repo, &session, &snaps)[0];
    assert!(open.before.is_none(), "no undo hint for a manual snapshot");
    assert!(open.note.as_deref().unwrap().contains("not trusted"));

    // The snapshot list may predate the guard: the record still resolves.
    write(&record.before, Some(&after));
    let ok = &for_session(&repo, &session, &[])[0];
    assert!(ok.changes.is_some(), "{ok:?}");
}

#[test]
fn file_to_directory_patch_excludes_the_subtree() {
    let t = TempRepo::new();
    t.write("base.txt", "x");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    t.write("foo", "file\n");
    let a = crate::snapshot::create(&repo, None).unwrap().snapshot;
    std::fs::remove_file(t.file("foo")).unwrap();
    t.write("foo/inner.txt", "SUBTREE\n");
    let b = crate::snapshot::create(&repo, None).unwrap().snapshot;
    let set = set_between(&repo, &a, &b);
    let changes = set.changes.clone().unwrap();
    let foo = changes.iter().find(|c| c.path == "foo").unwrap();
    let patch = file_patch(&repo, &set, foo).unwrap();
    assert!(
        patch.contains("deleted file mode") && patch.contains("-file"),
        "{patch}"
    );
    assert!(
        !patch.contains("SUBTREE") && !patch.contains("inner"),
        "{patch}"
    );
    let inner = changes.iter().find(|c| c.path == "foo/inner.txt").unwrap();
    let patch = file_patch(&repo, &set, inner).unwrap();
    assert!(
        patch.starts_with("diff --git a/foo/inner.txt b/foo/inner.txt\n"),
        "{patch}"
    );
    assert!(patch.contains("+++ b/foo/inner.txt\n@@ -0,0 +1 @@\n+SUBTREE"));
}

#[test]
fn crlf_and_non_utf8_content_patch_cleanly() {
    let t = TempRepo::new();
    t.write("crlf.txt", "one\r\ntwo\r\n");
    t.write("latin.txt", b"caf\xe9\n".as_slice());
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let a = crate::snapshot::create(&repo, None).unwrap().snapshot;
    t.write("crlf.txt", "one\r\nTWO\r\n");
    t.write("latin.txt", b"na\xefve\n".as_slice());
    t.write("new.bin", b"\xff\xfe raw".as_slice());
    t.write("empty.txt", "");
    let b = crate::snapshot::create(&repo, None).unwrap().snapshot;
    let set = set_between(&repo, &a, &b);
    let changes = set.changes.clone().unwrap();
    let patch = |p: &str| {
        let c = changes.iter().find(|c| c.path == p).unwrap();
        file_patch(&repo, &set, c).unwrap()
    };
    let crlf = patch("crlf.txt");
    assert!(crlf.contains("-two\n+TWO\n"), "{crlf}");
    assert!(!crlf.contains("\\u{d}"), "{crlf}");
    assert!(
        crlf.starts_with("diff --git a/crlf.txt b/crlf.txt\n"),
        "{crlf}"
    );
    assert!(
        crlf.contains("--- a/crlf.txt\n+++ b/crlf.txt\n@@"),
        "{crlf}"
    );

    let latin = patch("latin.txt");
    assert!(
        latin.contains("-caf\u{fffd}") && latin.contains("+na\u{fffd}ve"),
        "{latin}"
    );
    let raw = patch("new.bin");
    assert!(
        raw.contains("+\u{fffd}\u{fffd} raw\n\\ No newline at end of file"),
        "{raw}"
    );
    let empty = patch("empty.txt");
    assert!(
        empty.contains("new file mode") && !empty.contains("@@"),
        "{empty}"
    );
}

#[test]
fn binary_blobs_are_described() {
    let t = TempRepo::new();
    t.write("bin", b"\0one".as_slice());
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let a = crate::snapshot::create(&repo, None).unwrap().snapshot;
    t.write("bin", b"\0two".as_slice());
    t.write("added.bin", b"\0new".as_slice());
    let b = crate::snapshot::create(&repo, None).unwrap().snapshot;
    let set = set_between(&repo, &a, &b);
    for change in set.changes.as_ref().unwrap() {
        let patch = file_patch(&repo, &set, change).unwrap();
        assert!(patch.contains("Binary files"), "{patch}");
        assert!(
            !patch.contains(&change.new_oid),
            "blob IDs are not paths: {patch}"
        );
    }
}

#[test]
fn non_canonical_race_labels_are_rejected() {
    let t = TempRepo::new();
    t.write("base.txt", "x");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    crate::race::execute(
        &repo,
        &["mock:pass".into(), "mock:pass".into()],
        "p",
        None,
        None,
        None,
        None,
    )
    .unwrap();
    let id = crate::race::list(&repo).unwrap()[0].id.clone();
    let race = |n: &str| Session {
        source: Source::Race,
        label: format!("race {id}/{n}"),
        ..hook_session(&[])
    };
    assert!(for_session(&repo, &race("1"), &[])[0].changes.is_some());
    for bad in ["01", "+1", " 1", "1/1"] {
        let set = &for_session(&repo, &race(bad), &[])[0];
        assert!(
            set.note.as_deref() == Some("Invalid race attempt label."),
            "{bad}: {set:?}"
        );
    }
}

#[test]
fn a_shared_guard_is_computed_once_per_cache() {
    let t = TempRepo::new();
    t.write("base.txt", "x");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let id = guarded(&t, &repo, "one.txt");
    let snaps = crate::snapshot::list(&repo).unwrap();
    let mut cache = HashMap::new();
    let first = for_session_cached(&repo, &hook_session(&[Some(&id)]), &snaps, &mut cache);
    let guard = Session {
        source: Source::Guard,
        label: format!("guard {id}"),
        ..hook_session(&[])
    };
    let second = for_session_cached(&repo, &guard, &snaps, &mut cache);
    assert_eq!(cache.len(), 1);
    assert_eq!(first, second);
    assert!(first[0].changes.is_some());
}
