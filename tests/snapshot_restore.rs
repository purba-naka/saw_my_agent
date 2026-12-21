mod common;

use common::TempRepo;
use saw_my_agent::diff;
use saw_my_agent::error::Error;
use saw_my_agent::lock::Lock;
use saw_my_agent::restore::{self, Action};
use saw_my_agent::snapshot;
use saw_my_agent::store::Repo;

fn names(repo: &Repo, tree: &str) -> Vec<String> {
    repo.git()
        .run(&["ls-tree", "-r", "--name-only", tree])
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

#[test]
fn snapshot_captures_dirty_tree_and_leaves_user_state_untouched() {
    let t = TempRepo::new();
    t.write(".gitignore", "target/\n");
    t.write("a.txt", "one\n");
    t.commit_all("init");

    t.write("a.txt", "one\nchanged\n");
    t.write("staged.txt", "staged\n");
    t.git(&["add", "staged.txt"]);
    t.write("untracked.txt", "u\n");
    t.write("target/big.bin", "ignored");

    let before = t.user_state();
    let repo = Repo::open(t.path()).unwrap();
    let c = snapshot::create(&repo, Some("test")).unwrap();
    assert_eq!(
        before,
        t.user_state(),
        "snapshot must not change user git state"
    );

    let files = names(&repo, &c.snapshot.tree);
    assert!(files.contains(&"a.txt".to_string()));
    assert!(files.contains(&"staged.txt".to_string()));
    assert!(files.contains(&"untracked.txt".to_string()));
    assert!(
        !files.iter().any(|f| f.starts_with("target/")),
        "ignored files excluded"
    );
    assert_eq!(c.vs_head.modified, 1);
    assert_eq!(c.vs_head.added, 2);

    let leftovers: Vec<_> = std::fs::read_dir(repo.saw_dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("tmp-index-"))
        .collect();
    assert!(leftovers.is_empty(), "temp index must be cleaned up");
    assert_eq!(snapshot::list(&repo).unwrap().len(), 1);
}

#[test]
fn snapshot_is_byte_exact_even_with_autocrlf_enabled() {
    let t = TempRepo::new();
    t.git(&["config", "core.autocrlf", "true"]);
    t.write("crlf.txt", b"a\r\nb\r\n");
    t.write("lf.txt", b"a\nb\n");
    let repo = Repo::open(t.path()).unwrap();
    let c = snapshot::create(&repo, None).unwrap();
    for (name, expected) in [("crlf.txt", &b"a\r\nb\r\n"[..]), ("lf.txt", &b"a\nb\n"[..])] {
        let blob = repo
            .git()
            .run_bytes(&["cat-file", "blob", &format!("{}:{name}", c.snapshot.tree)])
            .unwrap();
        assert_eq!(blob, expected, "{name} must be stored byte for byte");
    }
}

#[test]
fn snapshot_works_in_repo_without_commits() {
    let t = TempRepo::new();
    t.write("first.txt", "hi");
    let repo = Repo::open(t.path()).unwrap();
    let c = snapshot::create(&repo, None).unwrap();
    assert_eq!(c.files, 1);
    assert_eq!(c.vs_head.added, 1);
}

#[test]
fn restore_dry_run_changes_nothing_and_apply_recovers_files() {
    let t = TempRepo::new();
    t.write("keep.txt", "keep\n");
    t.write("dir with space/ü.txt", "unicode\n");
    t.commit_all("init");
    t.write("keep.txt", "edited\n");
    t.write("untracked.txt", "precious\n");

    let repo = Repo::open(t.path()).unwrap();
    let snap = snapshot::create(&repo, None).unwrap().snapshot;

    t.write("keep.txt", "agent broke this\n");
    std::fs::remove_file(t.file("untracked.txt")).unwrap();
    std::fs::remove_file(t.file("dir with space/ü.txt")).unwrap();
    t.write("created_by_agent.txt", "new\n");

    let plan = restore::plan(&repo, &snap).unwrap();
    assert_eq!(
        t.read("keep.txt"),
        b"agent broke this\n",
        "planning must not modify files"
    );
    assert!(!t.exists("untracked.txt"));
    assert!(
        plan.actions
            .iter()
            .any(|a| matches!(a, Action::Delete { path } if path == "created_by_agent.txt"))
    );

    let report = restore::apply(&repo, &plan, false).unwrap();
    assert_eq!(t.read("keep.txt"), b"edited\n");
    assert_eq!(t.read("untracked.txt"), b"precious\n");
    assert_eq!(t.read("dir with space/ü.txt"), b"unicode\n");
    assert!(
        t.exists("created_by_agent.txt"),
        "new files kept without --delete-new"
    );
    assert_eq!(
        report.kept_new_files,
        vec!["created_by_agent.txt".to_string()]
    );
    assert!(!report.verified);

    let plan = restore::plan(&repo, &snap).unwrap();
    let report = restore::apply(&repo, &plan, true).unwrap();
    assert!(!t.exists("created_by_agent.txt"));
    assert!(
        report.verified,
        "tree must equal the snapshot after full restore"
    );
}

#[test]
fn restore_can_be_undone_through_its_safety_snapshot() {
    let t = TempRepo::new();
    t.write("f.txt", "v1\n");
    t.commit_all("init");
    let repo = Repo::open(t.path()).unwrap();
    let snap = snapshot::create(&repo, None).unwrap().snapshot;

    t.write("f.txt", "v2 unsaved work\n");
    let plan = restore::plan(&repo, &snap).unwrap();
    let report = restore::apply(&repo, &plan, true).unwrap();
    assert_eq!(t.read("f.txt"), b"v1\n");

    let safety = snapshot::resolve(&repo, &report.safety_snapshot).unwrap();
    let plan = restore::plan(&repo, &safety).unwrap();
    restore::apply(&repo, &plan, true).unwrap();
    assert_eq!(t.read("f.txt"), b"v2 unsaved work\n");
}

#[test]
fn restore_never_overwrites_files_that_are_ignored_now() {
    let t = TempRepo::new();
    t.write("seed.txt", "x");
    t.commit_all("init");
    t.write("data.log", "snapshot version\n");
    let repo = Repo::open(t.path()).unwrap();
    let snap = snapshot::create(&repo, None).unwrap().snapshot;

    t.write(".gitignore", "*.log\n");
    t.write("data.log", "ignored local data\n");
    let plan = restore::plan(&repo, &snap).unwrap();
    assert!(
        plan.actions
            .iter()
            .any(|a| matches!(a, Action::Skip { path, .. } if path == "data.log"))
    );
    restore::apply(&repo, &plan, true).unwrap();
    assert_eq!(t.read("data.log"), b"ignored local data\n");
}

#[test]
fn resolve_supports_prefix_latest_and_reports_missing() {
    let t = TempRepo::new();
    t.write("a", "1");
    let repo = Repo::open(t.path()).unwrap();
    let s = snapshot::create(&repo, None).unwrap().snapshot;
    assert_eq!(snapshot::resolve(&repo, &s.id[..8]).unwrap().id, s.id);
    assert_eq!(snapshot::resolve(&repo, "latest").unwrap().id, s.id);
    assert!(matches!(
        snapshot::resolve(&repo, "deadbeef"),
        Err(Error::SnapshotNotFound(_))
    ));
}

#[test]
fn diff_between_snapshots_lists_changes() {
    let t = TempRepo::new();
    t.write("a.txt", "1");
    t.write("b.txt", "1");
    let repo = Repo::open(t.path()).unwrap();
    let s1 = snapshot::create(&repo, None).unwrap().snapshot;
    t.write("a.txt", "2");
    std::fs::remove_file(t.file("b.txt")).unwrap();
    t.write("c.txt", "3");
    let s2 = snapshot::create(&repo, None).unwrap().snapshot;
    let changes = diff::diff_trees(repo.git(), &s1.tree, &s2.tree).unwrap();
    let c = diff::counts(&changes);
    assert_eq!((c.added, c.modified, c.deleted), (1, 1, 1));
}

#[test]
fn second_lock_is_refused_until_first_is_dropped() {
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    let first = Lock::acquire(repo.saw_dir()).unwrap();
    assert!(matches!(
        Lock::acquire(repo.saw_dir()),
        Err(Error::LockHeld(_))
    ));
    drop(first);
    assert!(Lock::acquire(repo.saw_dir()).is_ok());
}

#[test]
fn non_repository_is_reported_clearly() {
    let dir = tempfile::tempdir().unwrap();
    let err = Repo::open(dir.path()).unwrap_err();
    assert!(matches!(err, Error::NotARepo(_)), "got {err:?}");
}

#[test]
fn stale_plan_preserves_later_edits() {
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    t.write("a", "old");
    let snap = snapshot::create(&repo, None).unwrap().snapshot;
    t.write("a", "new");
    let plan = restore::plan(&repo, &snap).unwrap();
    t.write("a", "later");
    assert!(restore::apply(&repo, &plan, true).is_err());
    assert_eq!(t.read("a"), b"later");
}
#[test]
fn restore_does_not_clobber_temp_names() {
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    t.write("a", "old");
    let snap = snapshot::create(&repo, None).unwrap().snapshot;
    t.write("a", "new");
    t.write("a.saw-tmp", "mine");
    let plan = restore::plan(&repo, &snap).unwrap();
    restore::apply(&repo, &plan, false).unwrap();
    assert_eq!(t.read("a.saw-tmp"), b"mine");
}
#[test]
fn guard_does_not_record_arguments() {
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    let args = [
        "git".into(),
        "check-ref-format".into(),
        "refs/heads/private-token".into(),
    ];
    saw_my_agent::guard::run(&repo, t.path(), &args).unwrap();
    assert!(
        snapshot::list(&repo)
            .unwrap()
            .iter()
            .all(|s| !s.message.contains("private-token"))
    );
}
#[cfg(unix)]
#[test]
fn refuse_linked_parent() {
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    t.write("dir/a", "old");
    let snap = snapshot::create(&repo, None).unwrap().snapshot;
    std::fs::remove_dir_all(t.file("dir")).unwrap();
    let other = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(other.path(), t.file("dir")).unwrap();
    assert!(restore::plan(&repo, &snap).is_err());
    assert!(!other.path().join("a").exists());
}

#[test]
fn raw_capture_excludes_sensitive_files_before_writing_objects() {
    let t = TempRepo::new();
    t.write(".env", "synthetic-only-unique");
    t.write("dir/key.pem", "private");
    t.write(".gitattributes", "*.txt text eol=lf\n");
    t.write("a.txt", b"raw\r\n");
    let repo = Repo::open(t.path()).unwrap();
    let s = snapshot::create(&repo, None).unwrap().snapshot;
    let hash = t.git(&["hash-object", "--no-filters", ".env"]);
    assert!(
        !repo
            .git()
            .succeeds(&["cat-file", "-e", hash.trim()])
            .unwrap()
    );
    assert!(!names(&repo, &s.tree).contains(&"dir/key.pem".into()));
    assert_eq!(
        repo.git()
            .run_bytes(&["cat-file", "blob", &format!("{}:a.txt", s.tree)])
            .unwrap(),
        b"raw\r\n"
    );
    t.write(".env", "new");
    t.write("a.txt", "edited");
    let p = restore::plan(&repo, &s).unwrap();
    restore::apply(&repo, &p, true).unwrap();
    assert_eq!(t.read(".env"), b"new");
    assert_eq!(t.read("a.txt"), b"raw\r\n");
}

#[test]
fn linked_worktree_contends_for_common_lock() {
    let t = TempRepo::new();
    t.write("a", "v1");
    t.commit_all("base");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("linked");
    t.git(&[
        "worktree",
        "add",
        "--detach",
        path.to_str().unwrap(),
        "HEAD",
    ]);
    let repo = Repo::open(t.path()).unwrap();
    let linked = Repo::open(&path).unwrap();
    let held = Lock::acquire(repo.saw_dir()).unwrap();
    assert!(matches!(
        Lock::acquire(linked.saw_dir()),
        Err(Error::LockHeld(_))
    ));
    drop(held);
    assert!(Lock::acquire(linked.saw_dir()).is_ok());
}
#[test]
fn pending_restore_prevents_second_apply() {
    let t = TempRepo::new();
    t.write("a", "v1");
    let repo = Repo::open(t.path()).unwrap();
    let s = snapshot::create(&repo, None).unwrap().snapshot;
    t.write("a", "v2");
    let plan = restore::plan(&repo, &s).unwrap();
    let marker = repo.saw_dir().join("restore.pending");
    std::fs::write(&marker, &s.id).unwrap();
    assert!(restore::apply(&repo, &plan, true).is_err());
    assert_eq!(t.read("a"), b"v2");
    assert_eq!(std::fs::read_to_string(marker).unwrap(), s.id);
}

#[test]
fn recover_interrupted_restore_refuses_conflicts_and_handles_torn_completion() {
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    t.write("a", "original");
    t.write("b", "untouched");
    let safety = snapshot::create(&repo, None).unwrap().snapshot;
    t.write("a", "restored");
    t.write("b", "pending");
    let target = snapshot::create(&repo, None).unwrap().snapshot;
    t.write("b", "untouched");
    let header = serde_json::json!({"version":1,"safety":safety.id,"target":target.id,"root":repo.root(),"delete_new":false});
    let journal = repo.saw_dir().join("restore.pending");
    std::fs::write(
        &journal,
        format!("{header}\n{{\"index\":0,\"done\":false}}\n{{\"index\":"),
    )
    .unwrap();
    assert_eq!(restore::recover(&repo, false).unwrap().actions.len(), 1);
    assert_eq!(t.read("a"), b"restored");
    t.write("a", "later edit");
    assert!(restore::recover(&repo, true).is_err());
    assert_eq!(t.read("a"), b"later edit");
    assert!(journal.exists());
    t.write("a", "restored");
    restore::recover(&repo, true).unwrap();
    assert_eq!(t.read("a"), b"original");
    assert_eq!(t.read("b"), b"untouched");
    assert!(!journal.exists());
}
#[test]
fn windows_or_unix_linked_parent_is_not_restored() {
    let t = TempRepo::new();
    t.write("folder/a", "old");
    let repo = Repo::open(t.path()).unwrap();
    let snap = snapshot::create(&repo, None).unwrap().snapshot;
    std::fs::remove_dir_all(t.file("folder")).unwrap();
    let other = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(t.file("folder"))
            .arg(other.path())
            .output()
            .unwrap()
            .status
            .success()
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(other.path(), t.file("folder")).unwrap();
    assert!(
        restore::plan(&repo, &snap)
            .and_then(|p| restore::apply(&repo, &p, true))
            .is_err()
    );
    assert!(!other.path().join("a").exists());
}

#[test]
fn capture_batches_preserve_order_and_frame_arbitrary_bytes() {
    let t = TempRepo::new();
    let payload = b"\nblob\nmark :2\ndata 0\n\ndone\n\0\xff";
    t.write("a", payload);
    t.write("b", []);
    t.write("c", vec![0x80; 4 * 1024 * 1024]);
    t.write("d", vec![0xff; 4 * 1024 * 1024 + 1]);
    t.write("e", payload);
    let repo = Repo::open(t.path()).unwrap();
    let before = t.user_state();
    let tree = snapshot::capture_tree(&repo).unwrap();
    for name in ["a", "b", "c", "d", "e"] {
        assert_eq!(
            repo.git()
                .run_bytes(&["cat-file", "blob", &format!("{tree}:{name}")])
                .unwrap(),
            t.read(name)
        );
    }
    assert_eq!(t.user_state(), before);
    assert!(t.git(&["for-each-ref"]).is_empty());
}

#[test]
fn capture_preserves_binary_bytes_without_filters() {
    let t = TempRepo::new();
    t.write(".gitattributes", "*.bin text\n");
    let data = b"\0\xff\r\n".repeat(512 * 1024);
    std::fs::write(t.file("large file.bin"), &data).unwrap();
    let repo = Repo::open(t.path()).unwrap();
    let tree = snapshot::capture_tree(&repo).unwrap();
    let expected = repo
        .git()
        .pipe(&["hash-object", "--stdin"], &[], &data)
        .unwrap();
    assert_eq!(
        t.git(&["rev-parse", &format!("{tree}:large file.bin")])
            .trim(),
        expected.trim()
    );
}

#[cfg(unix)]
#[test]
fn capture_rejects_final_link_to_excluded_file() {
    let t = TempRepo::new();
    t.write(".env", "private bytes");
    std::os::unix::fs::symlink(".env", t.file("visible")).unwrap();
    let repo = Repo::open(t.path()).unwrap();
    let oid = t.git(&["hash-object", "--no-filters", ".env"]);
    assert!(snapshot::capture_tree(&repo).is_err());
    assert!(
        !repo
            .git()
            .succeeds(&["cat-file", "-e", oid.trim()])
            .unwrap()
    );
}

#[test]
fn pipe_with_stdin_data_completes_promptly() {
    let t = TempRepo::new();
    t.write("a.txt", "hello");
    let repo = Repo::open(t.path()).unwrap();
    let start = std::time::Instant::now();
    let out = repo
        .git()
        .pipe(
            &["hash-object", "-w", "--no-filters", "--stdin-paths"],
            &[],
            b"a.txt\n",
        )
        .unwrap();
    let expected = std::process::Command::new("git")
        .args(["hash-object", "--no-filters", "a.txt"])
        .current_dir(t.path())
        .output()
        .unwrap();
    assert!(expected.status.success());
    assert_eq!(
        out.trim(),
        String::from_utf8(expected.stdout).unwrap().trim()
    );
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "took {:?}",
        start.elapsed()
    );
}

#[cfg(unix)]
#[test]
fn toctou_race_never_writes_restored_content_outside_the_repository() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let t = TempRepo::new();
    t.write("subdir/target.txt", "original");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let snap = snapshot::create(&repo, None).unwrap().snapshot;

    let canary = tempfile::tempdir().unwrap();
    let canary_path = canary.path().to_path_buf();
    let subdir = t.file("subdir");
    let stop = Arc::new(AtomicBool::new(false));
    let racer_stop = stop.clone();
    let racer_subdir = subdir.clone();
    let racer_canary = canary_path.clone();
    let racer = std::thread::spawn(move || {
        while !racer_stop.load(Ordering::Relaxed) {
            let _ = std::fs::remove_dir_all(&racer_subdir);
            let _ = std::os::unix::fs::symlink(&racer_canary, &racer_subdir);
            std::thread::yield_now();
            let _ = std::fs::remove_file(&racer_subdir);
            let _ = std::fs::create_dir(&racer_subdir);
            std::thread::yield_now();
        }
    });

    // The setup below resets the dirty file between iterations. It must go
    // through the same capability-safe directory restore.rs itself uses,
    // otherwise an unguarded `std::fs::write` here (following the racer's
    // symlink on its own) would falsely implicate restore.rs for a leak
    // that is actually this test harness's own doing.
    let reset_dir =
        cap_std::fs::Dir::open_ambient_dir(t.path(), cap_std::ambient_authority()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut iterations = 0u32;
    while Instant::now() < deadline {
        iterations += 1;
        let _ = reset_dir.remove_dir_all("subdir");
        let _ = reset_dir.create_dir("subdir");
        let _ = reset_dir.write("subdir/target.txt", "not-yet-restored");
        if let Ok(plan) = restore::plan(&repo, &snap) {
            let _ = restore::apply(&repo, &plan, false);
        }
        assert!(
            !canary_path.join("target.txt").exists(),
            "restored content leaked outside the repository after {iterations} iterations"
        );
    }
    stop.store(true, Ordering::Relaxed);
    racer.join().unwrap();
    eprintln!("toctou race: {iterations} iterations, no leak observed");
}

#[cfg(unix)]
#[test]
fn toctou_race_never_captures_content_from_outside_the_repository() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let t = TempRepo::new();
    t.write("subdir/target.txt", "original");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();

    let canary = tempfile::tempdir().unwrap();
    let secret = "TOP-SECRET-content-outside-the-repository-should-never-be-captured";
    std::fs::write(canary.path().join("target.txt"), secret).unwrap();
    let secret_oid = repo
        .git()
        .pipe(&["hash-object", "--stdin"], &[], secret.as_bytes())
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    assert!(
        !repo
            .git()
            .succeeds(&["cat-file", "-e", &secret_oid])
            .unwrap(),
        "test bug: secret blob must not exist before the race starts"
    );

    let subdir = t.file("subdir");
    let stop = Arc::new(AtomicBool::new(false));
    let racer_stop = stop.clone();
    let racer_subdir = subdir.clone();
    let racer_canary = canary.path().to_path_buf();
    let racer = std::thread::spawn(move || {
        while !racer_stop.load(Ordering::Relaxed) {
            let _ = std::fs::remove_dir_all(&racer_subdir);
            let _ = std::os::unix::fs::symlink(&racer_canary, &racer_subdir);
            std::thread::yield_now();
            let _ = std::fs::remove_file(&racer_subdir);
            let _ = std::fs::create_dir(&racer_subdir);
            std::thread::yield_now();
        }
    });

    let reset_dir =
        cap_std::fs::Dir::open_ambient_dir(t.path(), cap_std::ambient_authority()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut iterations = 0u32;
    while Instant::now() < deadline {
        iterations += 1;
        let _ = reset_dir.remove_dir_all("subdir");
        let _ = reset_dir.create_dir("subdir");
        let _ = reset_dir.write("subdir/target.txt", "not-yet-captured");
        let _ = snapshot::create(&repo, None);
    }
    stop.store(true, Ordering::Relaxed);
    racer.join().unwrap();

    let leaked = repo
        .git()
        .succeeds(&["cat-file", "-e", &secret_oid])
        .unwrap();
    assert!(
        !leaked,
        "content from outside the repository was captured into the object database after {iterations} iterations"
    );
    eprintln!("capture race: {iterations} iterations, no leak observed");
}

#[test]
fn recovery_checks_hidden_files_without_overwriting_edits() {
    for delete_new in [false, true] {
        let t = TempRepo::new();
        let repo = Repo::open(t.path()).unwrap();
        t.write(".gitignore", "");
        t.write("local.log", "original");
        let safety = snapshot::create(&repo, None).unwrap().snapshot;
        t.write(".gitignore", "*.log\n");
        let target = snapshot::create(&repo, None).unwrap().snapshot;
        let header = serde_json::json!({"version":1,"safety":safety.id,"target":target.id,"root":repo.root(),"delete_new":delete_new});
        let journal = repo.saw_dir().join("restore.pending");
        std::fs::write(
            &journal,
            format!("{header}\n{{\"index\":0,\"done\":false}}\n{{\"index\":0,\"done\":true}}\n"),
        )
        .unwrap();
        t.write("local.log", "edited");
        assert!(matches!(
            restore::recover(&repo, true),
            Err(Error::Operational(_))
        ));
        assert_eq!(t.read("local.log"), b"edited");
        assert_eq!(t.read(".gitignore"), b"*.log\n");
        t.write("local.log", "original");
        assert_eq!(restore::recover(&repo, false).unwrap().actions.len(), 1);
        restore::recover(&repo, true).unwrap();
        assert_eq!(t.read("local.log"), b"original");
        assert!(!journal.exists());
    }
}

#[cfg(windows)]
#[test]
fn failed_replace_cleans_staging_and_preserves_foreign_temp() {
    use std::os::windows::fs::OpenOptionsExt;
    let t = TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    t.write("a", "target");
    let target = snapshot::create(&repo, None).unwrap().snapshot;
    t.write("a", "original");
    t.write(".saw-tmp-foreign", "mine");
    let plan = restore::plan(&repo, &target).unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(t.path().join("a"))
        .unwrap();
    let err = restore::apply(&repo, &plan, false).unwrap_err();
    assert!(err.to_string().contains("restoring a"), "{err}");
    drop(lock);
    assert!(
        !std::fs::read_dir(repo.saw_dir()).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".tmp"))
    );
    assert_eq!(t.read("a"), b"original");
    assert_eq!(t.read(".saw-tmp-foreign"), b"mine");
    restore::recover(&repo, true).unwrap();
}

fn mktree(t: &TempRepo, entries: &[(&str, &str, &str)]) -> String {
    use std::io::Write as _;
    let mut input = Vec::new();
    for (mode, oid, path) in entries {
        let kind = if *mode == "160000" { "commit" } else { "blob" };
        write!(input, "{mode} {kind} {oid}\t{path}\0").unwrap();
    }
    let mut child = std::process::Command::new("git")
        .args(["mktree", "-z", "--missing"])
        .current_dir(t.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn diff_trees_reports_type_mode_rename_newline_and_full_oids() {
    let t = TempRepo::new();
    t.write("x.txt", "one");
    t.write("y.txt", "two");
    let a = t.git(&["hash-object", "-w", "x.txt"]).trim().to_owned();
    let b = t.git(&["hash-object", "-w", "y.txt"]).trim().to_owned();
    let before = mktree(
        &t,
        &[
            ("100644", &a, "kind"),
            ("100644", &a, "mode"),
            ("100644", &b, "old_name"),
            ("100644", &a, "nl\npath"),
        ],
    );
    let after = mktree(
        &t,
        &[
            ("120000", &a, "kind"),
            ("100755", &a, "mode"),
            ("100644", &b, "new_name"),
            ("100644", &b, "nl\npath"),
        ],
    );
    let repo = Repo::open(t.path()).unwrap();
    let state = t.user_state();
    let ch = diff::diff_trees(repo.git(), &before, &after).unwrap();
    assert_eq!(t.user_state(), state);
    let by = |p: &str| ch.iter().find(|c| c.path == p).unwrap();
    assert_eq!(ch.len(), 5);
    assert_eq!(by("kind").status, diff::Status::TypeChanged);
    assert_eq!(by("kind").new_mode, "120000");
    let m = by("mode");
    assert_eq!(m.status, diff::Status::Modified);
    assert_eq!(
        (m.old_mode.as_str(), m.new_mode.as_str()),
        ("100644", "100755")
    );
    assert_eq!(m.old_oid, m.new_oid);
    assert_eq!(by("old_name").status, diff::Status::Deleted);
    assert_eq!(by("new_name").status, diff::Status::Added);
    assert_eq!(by("new_name").new_oid, b);
    let nl = by("nl\npath");
    assert_eq!(nl.status, diff::Status::Modified);
    assert_eq!(
        (nl.old_oid.as_str(), nl.new_oid.as_str()),
        (a.as_str(), b.as_str())
    );
    assert!(
        ch.iter()
            .all(|c| c.old_oid.len() == a.len() && c.new_oid.len() == a.len())
    );
}

#[test]
fn restore_plan_creates_absent_target() {
    let t = TempRepo::new();
    t.write("keep.txt", "k");
    t.write("dir/new.txt", "n");
    let repo = Repo::open(t.path()).unwrap();
    let s = snapshot::create(&repo, None).unwrap().snapshot;
    std::fs::remove_dir_all(t.file("dir")).unwrap();
    let plan = restore::plan(&repo, &s).unwrap();
    assert!(
        matches!(&plan.actions[..], [Action::Create { path, .. }] if path == "dir/new.txt"),
        "{:?}",
        plan.actions
    );
    assert!(s.created > 0);
}

// RST-003: an unreadable parent directory must make planning fail, never
// produce a Create for a path whose existence could not be checked.
#[test]
fn restore_plan_errors_when_target_metadata_is_permission_denied() {
    if common::running_as_root() {
        eprintln!("skipping: running as root bypasses permissions");
        return;
    }
    let t = TempRepo::new();
    t.write("keep.txt", "k\n");
    t.write("d/x.txt", "x\n");
    t.commit_all("init");
    let repo = Repo::open(t.path()).unwrap();
    let snap = snapshot::create(&repo, Some("with d")).unwrap().snapshot;
    let before = t.user_state();

    let result = {
        let _deny = common::DenyGuard::new(&t.file("d"));
        restore::plan(&repo, &snap)
    };
    // Must fail, and for the permission reason, not some unrelated error.
    let msg = match result {
        Err(e) => e.to_string().to_lowercase(),
        Ok(plan) => panic!("plan must fail on an unreadable path: {:?}", plan.actions),
    };
    assert!(msg.contains("denied"), "unexpected error: {msg}");
    assert_eq!(t.read("d/x.txt"), b"x\n");
    assert_eq!(before, t.user_state());
}
