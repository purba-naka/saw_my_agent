use super::*;

#[test]
fn latest_survives_equal_dates_and_reopening() {
    let dir = tempfile::tempdir().unwrap();
    crate::git::Git::init_fixture(dir.path());
    let repo = Repo::open(dir.path()).unwrap();
    let tree = repo.git().empty_tree().unwrap();
    let mut ids = Vec::new();
    for msg in ["a", "b", "c", "d"] {
        let id = repo
            .git()
            .run_env(
                &[
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.org",
                    "commit-tree",
                    &tree,
                    "-m",
                    msg,
                ],
                &[("GIT_COMMITTER_DATE", OsStr::new("1700000000 +0000"))],
            )
            .unwrap();
        ids.push(id.trim().to_owned());
    }
    ids.sort();
    for id in &ids {
        publish(&repo, id).unwrap();
    }
    let reopened = Repo::open(dir.path()).unwrap();
    assert_eq!(list(&reopened).unwrap().len(), 4);
    assert_eq!(resolve(&reopened, "latest").unwrap().id, ids[3]);
    repo.git()
        .run(&["update-ref", "--no-deref", "HEAD", &ids[0]])
        .unwrap();
    assert_eq!(repo.git().head_commit().unwrap().unwrap(), ids[0]);
    let created = create(&repo, None).unwrap();
    assert_eq!(
        repo.git()
            .run(&["rev-parse", &format!("{}^", created.snapshot.id)])
            .unwrap()
            .trim(),
        ids[0]
    );
    assert_eq!(resolve(&repo, "latest").unwrap().id, created.snapshot.id);
}

#[test]
fn large_file_threshold_is_inclusive() {
    assert!(!is_large(0));
    assert!(!is_large(LARGE_FILE_WARN_BYTES - 1));
    assert!(is_large(LARGE_FILE_WARN_BYTES));
    assert!(is_large(u64::MAX));
}

#[test]
fn bad_timestamp_is_an_error_not_epoch() {
    assert_eq!(parse_time("1700000000\n").unwrap(), 1_700_000_000);
    assert_eq!(parse_time("0").unwrap(), 0);
    for bad in ["", "abc", "-5", "1.5"] {
        assert!(matches!(parse_time(bad), Err(Error::Operational(_))));
    }
}

#[test]
fn ident_time_rejects_missing_or_malformed_dates() {
    assert_eq!(
        ident_time("A B <a@b> 1700000000 +0700"),
        Some(1_700_000_000)
    );
    assert_eq!(ident_time("x <x> 0 +0000"), Some(0));
    assert_eq!(ident_time("a <weird> name> 5 -0130"), Some(5));
    for bad in [
        "x <x> ",
        "x <x> 12",
        "x <x> abc +0000",
        "x <x> 1 0000",
        "x <x> 1 +0000 y",
        "no ident",
    ] {
        assert_eq!(ident_time(bad), None, "{bad}");
    }
}

#[test]
fn unreadable_ref_does_not_hide_healthy_snapshots() {
    let t = crate::race::common::TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let good = create(&repo, Some("good")).unwrap().snapshot;
    let tree = good.tree.clone();
    let body = format!("tree {tree}\nauthor x <x> \ncommitter x <x> \n\nbroken\n");
    let path = t.path().join("broken-commit");
    std::fs::write(&path, body).unwrap();
    let broken = t
        .git(&[
            "hash-object",
            "-t",
            "commit",
            "-w",
            "--literally",
            "broken-commit",
        ])
        .trim()
        .to_string();
    t.git(&[
        "update-ref",
        &format!("{SNAPSHOT_REF_PREFIX}broken"),
        &broken,
    ]);

    let (all, bad) = list_checked(&repo).unwrap();
    assert_eq!(all.iter().map(|s| &s.id).collect::<Vec<_>>(), [&good.id]);
    assert_eq!(bad, [format!("{SNAPSHOT_REF_PREFIX}broken")]);
    assert_eq!(resolve(&repo, "latest").unwrap().id, good.id);

    t.git(&["update-ref", LATEST, &broken]);
    assert!(matches!(list(&repo), Err(Error::Operational(_))));
}
