use super::*;

#[test]
fn public_guard_respects_repo_lock() {
    let t = crate::race::common::TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    let _lock = crate::lock::Lock::acquire(repo.saw_dir()).unwrap();
    assert!(matches!(
        run(&repo, t.path(), &["unused-command".into()]),
        Err(Error::LockHeld(_))
    ));
}

#[cfg(unix)]
#[test]
fn signal_still_records_changed_file() {
    let t = crate::race::common::TempRepo::new();
    t.write("a", "before");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let command = ["sh", "-c", "echo after > a; kill -TERM $$"].map(String::from);
    let report = run(&repo, t.path(), &command).unwrap();
    assert_eq!(report.exit_code, 128 + libc::SIGTERM);
    assert!(report.changes.iter().any(|change| change.path == "a"));
    assert_eq!(
        linked_before(&report.after),
        Some(report.before.id.as_str())
    );
}

#[test]
fn live_ids_are_scoped_and_expire_even_without_after() {
    let t = crate::race::common::TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let nested = t.path().join("nested");
    fs::create_dir(&nested).unwrap();
    let child = Repo::open(&nested).unwrap();
    let other = crate::race::common::TempRepo::new();
    let before = snapshot::create(&repo, Some("guard before"))
        .unwrap()
        .snapshot;
    let (a, lease) = Manifest::start(&repo, &before).unwrap();
    let (b, _lease) = Manifest::start(&repo, &before).unwrap();
    assert_ne!(a.guard_id, b.guard_id);
    assert_eq!(active_guard(&child, &a.guard_id), Some(a.guard_id.clone()));
    assert_eq!(
        active_guard(&Repo::open(other.path()).unwrap(), &a.guard_id),
        None
    );
    for bad in ["g", "g01", "g../lock", "g1/../../x", "g1\\x", "g1:stream"] {
        assert!(guard_dir(&repo, bad).is_err());
    }
    drop(lease);
    assert_eq!(active_guard(&repo, &a.guard_id), None);
    assert_eq!(active_guard(&repo, &b.guard_id), Some(b.guard_id.clone()));
}

#[test]
fn status_comes_from_one_record_and_finished_beats_held_lock() {
    let t = crate::race::common::TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let before = snapshot::create(&repo, Some("guard before"))
        .unwrap()
        .snapshot;
    let (mut m, lease) = Manifest::start(&repo, &before).unwrap();
    let (record, running) = guard_status(&repo, &m.guard_id).unwrap();
    assert!(running && record.after.is_none());

    // The window `execute` now has: manifest finished, lock not yet
    // released. It must read as finished, never as running.
    m.after = Some(before.id.clone());
    m.save(&repo).unwrap();
    let (record, running) = guard_status(&repo, &m.guard_id).unwrap();
    assert!(!running && record.after.is_some());
    drop(lease);
    assert!(!guard_status(&repo, &m.guard_id).unwrap().1);
}

#[test]
fn guard_pairs_need_matching_messages() {
    let t = crate::race::common::TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let r = run(&repo, t.path(), &["git".into(), "--version".into()]).unwrap();
    assert!(is_guard_before(&r.before) && is_guard_pair(&r.before, &r.after));
    assert!(!is_guard_pair(&r.after, &r.before), "swapped");
    assert!(!is_guard_before(&r.after));
    t.write("a", "2");
    let manual = snapshot::create(&repo, None).unwrap().snapshot;
    assert!(!is_guard_pair(&manual, &r.after) && !is_guard_pair(&r.before, &manual));
}

#[test]
fn after_failure_still_releases_lock() {
    let t = crate::race::common::TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    crate::workspace::arm_failpoint("guard-after");
    let command = ["git".to_string(), "--version".to_string()];
    assert!(execute(&repo, t.path(), &command, None, true).is_err());
    let id = guard_ids(&repo).pop().unwrap();
    let (record, running) = guard_status(&repo, &id).unwrap();
    assert!(record.after.is_none() && !running);
}

#[test]
fn last_session_pairs_before_and_after() {
    let t = crate::race::common::TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    assert!(last_session(&repo).unwrap().is_none(), "no guard yet");

    snapshot::create(&repo, Some("manual")).unwrap();
    assert!(
        last_session(&repo).unwrap().is_none(),
        "manual snapshots are not sessions"
    );

    let cmd = ["git".to_string(), "--version".to_string()];
    let r = run(&repo, t.path(), &cmd).unwrap();
    let dir = fs::read_dir(repo.saw_dir().join("guards"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let manifest: Manifest =
        serde_json::from_reader(File::open(dir.join("guard.json")).unwrap()).unwrap();
    assert_eq!(manifest.before, r.before.id);
    assert_eq!(manifest.after.as_ref(), Some(&r.after.id));
    assert_eq!(active_guard(&repo, &manifest.guard_id), None);
    let s = last_session(&repo).unwrap().unwrap();
    assert_eq!(s.before.id, r.before.id);
    assert_eq!(s.after.unwrap().id, r.after.id);

    // A session that never finished: only its before snapshot exists.
    // Different content, so it cannot be byte-identical (same commit id)
    // to the earlier before snapshot taken within the same second.
    t.write("a", "2");
    let orphan = snapshot::create(&repo, Some("guard before"))
        .unwrap()
        .snapshot;
    let s = last_session(&repo).unwrap().unwrap();
    assert_eq!(s.before.id, orphan.id);
    assert!(s.after.is_none());
}

#[test]
fn after_capture_failure_keeps_recovery_id_and_child_exit() {
    let t = crate::race::common::TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let command: Vec<String> = ["git", "rev-parse", "--verify", "-q", "does-not-exist"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    crate::workspace::arm_failpoint("guard-after");
    let err = execute(&repo, t.path(), &command, None, true).unwrap_err();
    assert_eq!(err.exit_code(), 70);
    let msg = err.to_string();
    let snaps = snapshot::list(&repo).unwrap();
    assert_eq!(snaps.len(), 1, "only the recovery snapshot exists");
    assert!(msg.contains(snaps[0].id.as_str()), "{msg}");
    assert!(msg.contains("after snapshot"), "{msg}");
    assert!(msg.contains("exit 1"), "{msg}");
}
