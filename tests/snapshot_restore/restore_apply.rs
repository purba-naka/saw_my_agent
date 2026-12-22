use crate::common;
use crate::common::TempRepo;
use saw_my_agent::restore::{self, Action};
use saw_my_agent::snapshot;
use saw_my_agent::store::Repo;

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
