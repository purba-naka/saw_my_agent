use crate::common::TempRepo;
use saw_my_agent::restore;
use saw_my_agent::snapshot;
use saw_my_agent::store::Repo;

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
