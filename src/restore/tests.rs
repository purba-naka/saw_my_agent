use super::planning::occupied;
use super::*;

#[test]
fn rejects_unsafe_paths() {
    assert!(validate_path("src/a.rs").is_ok());
    assert!(validate_path("../x").is_err());
    assert!(validate_path("a/../../x").is_err());
    assert!(validate_path(".git/config").is_err());
    assert!(validate_path(".GIT/config").is_err());
    assert!(validate_path("").is_err());
    #[cfg(unix)]
    assert!(validate_path("/etc/passwd").is_err());
}

#[test]
fn occupied_distinguishes_absent_from_present() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("here.txt"), b"x").unwrap();
    std::fs::create_dir(tmp.path().join("sub")).unwrap();
    let dir = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
    assert!(occupied(&dir, "here.txt").unwrap());
    assert!(occupied(&dir, "sub").unwrap());
    assert!(!occupied(&dir, "missing.txt").unwrap());
    assert!(!occupied(&dir, "sub/missing.txt").unwrap());
    assert!(!occupied(&dir, "here.txt/child").unwrap());
}

fn stray_temps(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_owned()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().to_string_lossy().into_owned();
            if name == ".git" && d != dir {
                continue;
            }
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else if name.starts_with(".tmp") {
                out.push(e.path());
            }
        }
    }
    out
}

/// Fails `stage` on its `hit`-th occurrence during apply and proves the
/// journal lets `recover` roll back, after which a fresh restore succeeds.
fn fail_midway(stage: &'static str, hit: u32) {
    fail_midway_for(stage, hit, &[]);
}

/// Like `fail_midway`, restoring only `paths` (empty: everything).
fn fail_midway_for(stage: &'static str, hit: u32, paths: &[&str]) {
    let paths: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
    let t = crate::race::common::TempRepo::new();
    for f in ["a.txt", "b.txt", "c.txt", "keep.txt"] {
        t.write(f, format!("committed {f}"));
    }
    t.commit_all("base");
    let target_files = [
        ("a.txt", "target a"),
        ("b.txt", "target b"),
        ("c.txt", "target c"),
        ("d.txt", "target d"),
    ];
    for (f, c) in target_files {
        t.write(f, c);
    }
    let repo = Repo::open(t.path()).unwrap();
    let target = snapshot::create(&repo, Some("target")).unwrap().snapshot;
    for f in ["a.txt", "b.txt", "c.txt"] {
        t.write(f, format!("current {f}"));
    }
    std::fs::remove_file(t.file("d.txt")).unwrap();
    let current: Vec<(String, Vec<u8>)> = ["a.txt", "b.txt", "c.txt"]
        .iter()
        .map(|f| (f.to_string(), t.read(f)))
        .collect();
    let head = t.git(&["rev-parse", "HEAD"]);
    let index = t.git(&["ls-files", "-s"]);
    let state = t.user_state();

    let p = plan_paths(&repo, &target, &paths).unwrap();
    FAILPOINT.with(|f| f.set(Some((stage, hit))));
    let err = apply(&repo, &p, true);
    let armed = FAILPOINT.with(|f| f.replace(None));
    assert!(err.is_err(), "{stage}: apply should fail");
    assert!(armed.is_none(), "{stage}: failpoint never fired");
    assert!(
        stray_temps(repo.saw_dir()).is_empty(),
        "{stage}: temp in saw"
    );
    assert!(stray_temps(t.path()).is_empty(), "{stage}: temp in tree");
    let pending = repo.saw_dir().join("restore.pending");
    assert!(pending.exists(), "{stage}: journal missing");
    assert_eq!(t.read("keep.txt"), b"committed keep.txt");

    recover(&repo, true).unwrap();
    assert!(!pending.exists(), "{stage}: journal retained");
    for (f, c) in &current {
        assert_eq!(&t.read(f), c, "{stage}: {f} not rolled back");
    }
    assert!(!t.exists("d.txt"), "{stage}: d.txt not rolled back");

    let p = plan_paths(&repo, &target, &paths).unwrap();
    apply(&repo, &p, true).unwrap();
    assert!(!pending.exists());
    for (f, c) in target_files {
        if select::is_chosen(&paths, f) {
            assert_eq!(t.read(f), c.as_bytes(), "{stage}: {f} not restored");
        } else if let Some((_, before)) = current.iter().find(|(name, _)| name == f) {
            assert_eq!(&t.read(f), before, "{stage}: {f} was not chosen");
        } else {
            assert!(!t.exists(f), "{stage}: {f} was not chosen");
        }
    }
    assert_eq!(t.read("keep.txt"), b"committed keep.txt");
    assert!(stray_temps(repo.saw_dir()).is_empty());
    assert!(stray_temps(t.path()).is_empty());
    assert_eq!(t.git(&["rev-parse", "HEAD"]), head);
    assert_eq!(t.git(&["ls-files", "-s"]), index);
    // Worktree content differs now; refs, stash and index must not.
    assert_eq!(t.user_state()[1..], state[1..]);
}

#[test]
fn recovers_after_write_failure() {
    fail_midway("write", 2);
}

#[test]
fn recovers_after_sync_failure() {
    fail_midway("sync", 2);
}

#[cfg(unix)]
#[test]
fn recovers_after_chmod_failure() {
    fail_midway("chmod", 2);
}

#[test]
fn recovers_after_second_verify_failure() {
    fail_midway("verify2", 2);
}

#[test]
fn recovers_after_rename_failure() {
    fail_midway("link", 2);
}

#[test]
fn recovers_after_hard_link_failure() {
    // Fourth write is d.txt, the only Added file, so it uses hard_link.
    fail_midway("link", 4);
}

#[test]
fn recovers_a_restore_of_some_files() {
    for stage in ["write", "verify2", "link"] {
        // `a.txt` is not chosen, so places in the journal have a gap.
        fail_midway_for(stage, 1, &["b.txt", "d.txt"]);
        fail_midway_for(stage, 2, &["b.txt", "d.txt"]);
        fail_midway_for(stage, 1, &["c.txt"]);
    }
}

/// Makes `before`, takes the target, makes `after`, and lets a restore of
/// everything fail at `stage`. The files must be as in `after` again.
fn roll_back_after(
    stage: &'static str,
    hit: u32,
    before: impl Fn(&crate::race::common::TempRepo),
    after: impl Fn(&crate::race::common::TempRepo),
) {
    let t = crate::race::common::TempRepo::new();
    before(&t);
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let target = snapshot::create(&repo, None).unwrap().snapshot;
    after(&t);
    let files = || {
        let mut found = Vec::new();
        let mut stack = vec![t.path().to_owned()];
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).unwrap() {
                let path = e.unwrap().path();
                match (path.ends_with(".git"), path.is_dir()) {
                    (true, _) => {}
                    (_, true) => stack.push(path),
                    _ => found.push((path.clone(), std::fs::read(&path).unwrap())),
                }
            }
        }
        found.sort();
        found
    };
    let expected = files();
    let p = plan(&repo, &target).unwrap();
    FAILPOINT.with(|f| f.set(Some((stage, hit))));
    let result = apply(&repo, &p, true);
    assert!(FAILPOINT.with(|f| f.replace(None)).is_none(), "never fired");
    assert!(result.is_err());
    recover(&repo, false).unwrap();
    recover(&repo, true).unwrap_or_else(|e| panic!("{stage} {hit}: {e}"));
    assert_eq!(files(), expected, "{stage} {hit}");
    assert!(!repo.saw_dir().join("restore.pending").exists());

    let p = plan(&repo, &target).unwrap();
    apply(&repo, &p, true).unwrap();
}

#[test]
fn recovers_when_a_file_took_the_place_of_a_folder() {
    for (stage, hit) in [("write", 1), ("write", 2), ("link", 1), ("link", 2)] {
        roll_back_after(
            stage,
            hit,
            |t| {
                t.write("a/b.js", "b");
                t.write("a/deep/c.js", "c");
            },
            |t| {
                std::fs::remove_dir_all(t.file("a")).unwrap();
                t.write("a", "file");
            },
        );
    }
}

#[test]
fn recovers_when_a_folder_took_the_place_of_a_file() {
    roll_back_after(
        "write",
        1,
        |t| {
            t.write("a", "file");
            t.write("z.js", "z");
        },
        |t| {
            std::fs::remove_file(t.file("a")).unwrap();
            t.write("a/b.js", "b");
            t.write("z.js", "agent");
        },
    );
}

#[test]
fn recovers_when_restored_ignore_rules_show_a_file() {
    for folder in ["", "web/"] {
        roll_back_after(
            "write",
            2,
            |t| {
                t.write(&format!("{folder}.gitignore"), "dist\n");
                t.write(&format!("{folder}b.js"), "b");
            },
            |t| {
                t.write(&format!("{folder}.gitignore"), "dist\n*.log\n");
                t.write(&format!("{folder}app.log"), "log");
                t.write(&format!("{folder}b.js"), "agent");
            },
        );
    }
}

#[test]
fn recovery_keeps_a_file_put_where_one_has_to_return() {
    let t = crate::race::common::TempRepo::new();
    t.write("a/b.js", "b");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let target = snapshot::create(&repo, None).unwrap().snapshot;
    std::fs::remove_dir_all(t.file("a")).unwrap();
    t.write("a", "file");
    let p = plan(&repo, &target).unwrap();
    FAILPOINT.with(|f| f.set(Some(("write", 1))));
    apply(&repo, &p, true).unwrap_err();
    t.write("a/mine.txt", "mine");
    assert!(recover(&repo, true).is_err());
    assert_eq!(t.read("a/mine.txt"), b"mine");
}

#[test]
fn recovers_when_restored_ignore_rules_show_a_nested_repository() {
    let t = crate::race::common::TempRepo::new();
    t.write(".gitignore", "dist\n");
    t.write("b.js", "b");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let target = snapshot::create(&repo, None).unwrap().snapshot;
    t.write(".gitignore", "dist\nvendor\n");
    t.write("vendor/x", "x");
    t.git(&["init", "-q", "vendor"]);
    t.write("b.js", "agent");
    let p = plan(&repo, &target).unwrap();
    FAILPOINT.with(|f| f.set(Some(("write", 2))));
    apply(&repo, &p, true).unwrap_err();

    let preview = recover(&repo, false).unwrap_err().to_string();
    assert!(preview.contains("recover --apply puts back"), "{preview}");
    assert_eq!(t.read(".gitignore"), b"dist\n", "a preview writes nothing");
    recover(&repo, true).unwrap();
    assert_eq!(t.read(".gitignore"), b"dist\nvendor\n");
    assert_eq!(t.read("b.js"), b"agent");
    assert_eq!(t.read("vendor/x"), b"x");
    assert!(!repo.saw_dir().join("restore.pending").exists());
    snapshot::create(&repo, None).unwrap();
}

/// A restore of folder `a/` over a file `a` that stops at the first write.
fn stopped_in_a_folder() -> (crate::race::common::TempRepo, Repo) {
    let t = crate::race::common::TempRepo::new();
    t.write("a/deep/b.js", "b");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let target = snapshot::create(&repo, None).unwrap().snapshot;
    std::fs::remove_dir_all(t.file("a")).unwrap();
    t.write("a", "file");
    let p = plan(&repo, &target).unwrap();
    FAILPOINT.with(|f| f.set(Some(("write", 1))));
    apply(&repo, &p, true).unwrap_err();
    (t, repo)
}

#[test]
fn recovery_keeps_folders_the_user_made() {
    let (t, repo) = stopped_in_a_folder();
    std::fs::create_dir_all(t.file("a/mine/x")).unwrap();
    assert!(recover(&repo, true).is_err());
    assert!(t.exists("a/mine/x"));
    std::fs::remove_dir_all(t.file("a/mine")).unwrap();
    recover(&repo, true).unwrap();
    assert_eq!(t.read("a"), b"file");
}

#[test]
fn recovery_sees_a_blocked_folder_before_it_writes() {
    let t = crate::race::common::TempRepo::new();
    t.write("b.js", "b");
    t.write("z.js", "z");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let target = snapshot::create(&repo, None).unwrap().snapshot;
    t.write("b.js", "agent");
    t.write("n/new.js", "new");
    t.write("z.js", "agent");
    let p = plan(&repo, &target).unwrap();
    // `b.js` is written and `n/new.js` deleted before `z.js` fails.
    FAILPOINT.with(|f| f.set(Some(("write", 2))));
    apply(&repo, &p, true).unwrap_err();
    t.write(".git/info/exclude", "n\n");
    t.write("n", "mine");
    assert!(recover(&repo, true).is_err());
    assert_eq!(t.read("b.js"), b"b", "nothing was rolled back halfway");
    std::fs::remove_file(t.file("n")).unwrap();
    recover(&repo, true).unwrap();
    assert_eq!(t.read("b.js"), b"agent");
    assert_eq!(t.read("n/new.js"), b"new");
}
