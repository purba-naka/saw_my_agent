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

    let p = plan(&repo, &target).unwrap();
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

    let p = plan(&repo, &target).unwrap();
    apply(&repo, &p, true).unwrap();
    assert!(!pending.exists());
    for (f, c) in target_files {
        assert_eq!(t.read(f), c.as_bytes(), "{stage}: {f} not restored");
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
