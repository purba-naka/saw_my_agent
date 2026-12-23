//! Restoring only some files and folders.

use crate::common::TempRepo;
use saw_my_agent::error::Error;
use saw_my_agent::restore::{self, Action, Plan};
use saw_my_agent::snapshot::{self, Snapshot};
use saw_my_agent::store::Repo;

fn plan(repo: &Repo, snap: &Snapshot, paths: &[&str]) -> Result<Plan, Error> {
    let paths: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
    restore::plan_paths(repo, snap, &paths)
}

fn take(repo: &Repo) -> Snapshot {
    snapshot::create(repo, None).unwrap().snapshot
}

/// An agent edited two files, deleted one and added two.
fn after_an_agent(t: &TempRepo) -> (Repo, Snapshot) {
    t.write("a.js", "a\n");
    t.write("web/b.js", "b\n");
    t.write("web/gone.js", "gone\n");
    t.commit_all("init");
    let repo = Repo::open(t.path()).unwrap();
    let snap = take(&repo);
    t.write("a.js", "agent\n");
    t.write("web/b.js", "agent\n");
    std::fs::remove_file(t.file("web/gone.js")).unwrap();
    t.write("web/new.js", "new\n");
    t.write("new.js", "new\n");
    (repo, snap)
}

#[test]
fn only_the_chosen_files_are_written() {
    let t = TempRepo::new();
    let (repo, snap) = after_an_agent(&t);
    let state = t.user_state();
    let p = plan(&repo, &snap, &["a.js"]).unwrap();
    assert_eq!(p.actions.len(), 1);
    let report = restore::apply(&repo, &p, false).unwrap();
    assert_eq!((report.written, report.verified), (1, true));
    assert!(report.other_changes.is_empty());
    assert_eq!(t.read("a.js"), b"a\n");
    assert_eq!(t.read("web/b.js"), b"agent\n");
    assert!(!t.exists("web/gone.js") && t.exists("web/new.js"));
    assert_eq!(t.user_state()[1..], state[1..], "refs, stash and index");

    // The safety snapshot takes it back, again for one file.
    let safety = snapshot::resolve(&repo, &report.safety_snapshot).unwrap();
    let p = plan(&repo, &safety, &["a.js"]).unwrap();
    restore::apply(&repo, &p, false).unwrap();
    assert_eq!(t.read("a.js"), b"agent\n");
}

#[test]
fn a_folder_brings_back_what_is_below_it() {
    let t = TempRepo::new();
    let (repo, snap) = after_an_agent(&t);
    let p = plan(&repo, &snap, &["web"]).unwrap();
    let report = restore::apply(&repo, &p, false).unwrap();
    assert_eq!(report.kept_new_files, ["web/new.js"]);
    assert!(!report.verified, "a new file was kept");
    assert_eq!(t.read("web/b.js"), b"b\n");
    assert_eq!(t.read("web/gone.js"), b"gone\n");
    assert_eq!(t.read("a.js"), b"agent\n");

    let p = plan(&repo, &snap, &["web"]).unwrap();
    let report = restore::apply(&repo, &p, true).unwrap();
    assert_eq!((report.deleted, report.verified), (1, true));
    assert!(!t.exists("web/new.js"));
    assert!(t.exists("new.js"), "new, but not chosen");
}

#[test]
fn one_path_without_changes_stops_everything() {
    let t = TempRepo::new();
    let (repo, snap) = after_an_agent(&t);
    t.write(".env", "SECRET=1\n");
    for (wrong, why) in [
        ("typo.js", "misspelled"),
        ("we", "misspelled"),
        (".env", "secrets"),
    ] {
        let err = plan(&repo, &snap, &["a.js", wrong]).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains(why), "{err}");
    }
    assert_eq!(t.read("a.js"), b"agent\n");
}

#[test]
fn a_plan_is_bound_to_its_paths() {
    let t = TempRepo::new();
    let (repo, snap) = after_an_agent(&t);
    let mut p = plan(&repo, &snap, &["a.js"]).unwrap();
    p.paths = vec!["web".into()];
    assert!(restore::apply(&repo, &p, false).is_err());
    assert_eq!(t.read("web/b.js"), b"agent\n");
    assert!(!repo.saw_dir().join("restore.pending").exists());
}

#[test]
fn a_file_in_place_of_a_folder_is_explained() {
    let t = TempRepo::new();
    t.write("a/b.js", "b\n");
    t.commit_all("init");
    let repo = Repo::open(t.path()).unwrap();
    let snap = take(&repo);
    std::fs::remove_dir_all(t.file("a")).unwrap();
    t.write("a", "file\n");
    let err = plan(&repo, &snap, &["a/b.js"]).unwrap_err();
    assert!(err.to_string().contains("choose a instead"), "{err}");
    for paths in [&["a"][..], &[]] {
        let p = plan(&repo, &snap, paths).unwrap();
        let err = restore::apply(&repo, &p, false).unwrap_err();
        assert!(err.to_string().contains("use --delete-new"), "{err}");
        assert_eq!(t.read("a"), b"file\n");
        assert!(!repo.saw_dir().join("restore.pending").exists());
    }
    let p = plan(&repo, &snap, &["a"]).unwrap();
    restore::apply(&repo, &p, true).unwrap();
    assert_eq!(t.read("a/b.js"), b"b\n");
}

#[test]
fn a_folder_in_place_of_a_file_can_be_undone() {
    let t = TempRepo::new();
    t.write("a", "file\n");
    t.commit_all("init");
    let repo = Repo::open(t.path()).unwrap();
    let snap = take(&repo);
    std::fs::remove_file(t.file("a")).unwrap();
    t.write("a/b.js", "new\n");
    let p = plan(&repo, &snap, &["a/b.js"]).unwrap();
    assert_eq!(
        p.actions,
        [Action::Delete {
            path: "a/b.js".into()
        }]
    );
    let p = plan(&repo, &snap, &["a"]).unwrap();
    let report = restore::apply(&repo, &p, true).unwrap();
    assert_eq!(report.skipped, ["a"]);
    assert!(!t.exists("a"), "the empty folder is removed");
    let p = plan(&repo, &snap, &["a"]).unwrap();
    assert!(restore::apply(&repo, &p, false).unwrap().verified);
    assert_eq!(t.read("a"), b"file\n");
}

#[test]
fn ignore_rules_do_not_confuse_the_check_afterwards() {
    // The restored file is ignored by the rules of today.
    let t = TempRepo::new();
    t.write("x.log", "log\n");
    let repo = Repo::open(t.path()).unwrap();
    let snap = take(&repo);
    std::fs::remove_file(t.file("x.log")).unwrap();
    t.write(".gitignore", "*.log\n");
    let p = plan(&repo, &snap, &["x.log"]).unwrap();
    assert!(matches!(&p.actions[..], [Action::Create { .. }]));
    let report = restore::apply(&repo, &p, false).unwrap();
    assert!(report.verified);
    assert_eq!(t.read("x.log"), b"log\n");
    assert!(!repo.saw_dir().join("restore.pending").exists());

    // Restored rules hide a file that nobody touched.
    let t = TempRepo::new();
    t.write(".gitignore", "*.log\n");
    let repo = Repo::open(t.path()).unwrap();
    let snap = take(&repo);
    t.write(".gitignore", "");
    t.write("y.log", "log\n");
    let p = plan(&repo, &snap, &[".gitignore"]).unwrap();
    let report = restore::apply(&repo, &p, false).unwrap();
    assert_eq!(report.other_changes, ["y.log"]);
    assert_eq!(t.read("y.log"), b"log\n");
}

#[test]
fn ignore_rules_that_show_a_file_do_not_fail_the_restore() {
    for paths in [&["web"][..], &["."], &[]] {
        let t = TempRepo::new();
        t.write("web/.gitignore", "dist\n");
        t.write("web/b.js", "b\n");
        let repo = Repo::open(t.path()).unwrap();
        let snap = take(&repo);
        t.write("web/.gitignore", "dist\n*.log\n");
        t.write("web/app.log", "log\n");
        t.write("web/b.js", "agent\n");
        let p = plan(&repo, &snap, paths).unwrap();
        let report = restore::apply(&repo, &p, false).unwrap();
        assert_eq!(report.other_changes, ["web/app.log"]);
        assert!(
            !report.verified,
            "the folder has a file the snapshot has not"
        );
        assert_eq!(t.read("web/b.js"), b"b\n");
        assert_eq!(t.read("web/app.log"), b"log\n");
        assert!(!repo.saw_dir().join("restore.pending").exists());
    }
}

#[test]
fn a_nested_repository_that_shows_up_does_not_fail_the_restore() {
    for paths in [&["web/.gitignore"][..], &["web"], &["."], &[]] {
        let t = TempRepo::new();
        t.write("web/.gitignore", "dist\n");
        let repo = Repo::open(t.path()).unwrap();
        let snap = take(&repo);
        t.write("web/.gitignore", "dist\nvendor\n");
        t.write("web/vendor/x", "x");
        t.git(&["init", "-q", "web/vendor"]);
        let p = plan(&repo, &snap, paths).unwrap();
        let report = restore::apply(&repo, &p, false).unwrap();
        assert_eq!(report.written, 1);
        assert!(!report.verified, "the tree could not be looked at");
        assert_eq!(t.read("web/.gitignore"), b"dist\n");
        assert!(!repo.saw_dir().join("restore.pending").exists());
    }
}

#[test]
fn a_repository_in_place_of_a_file_is_still_refused() {
    let t = TempRepo::new();
    t.write("a", "file\n");
    t.commit_all("init");
    std::fs::remove_file(t.file("a")).unwrap();
    t.write("a/x", "x");
    t.git(&["init", "-q", "a"]);
    let repo = Repo::open(t.path()).unwrap();
    assert!(snapshot::create(&repo, None).is_err());
}

#[test]
fn a_file_in_another_case_than_the_folder_is_named() {
    let t = TempRepo::new();
    t.write("a/b.js", "b\n");
    t.commit_all("init");
    let repo = Repo::open(t.path()).unwrap();
    let snap = take(&repo);
    std::fs::remove_dir_all(t.file("a")).unwrap();
    t.write("A", "file\n");
    // On a disk that ignores case the folder has to wait for a second try.
    for _ in 0..2 {
        if let Ok(p) = plan(&repo, &snap, &[]) {
            restore::apply(&repo, &p, true).unwrap();
        }
    }
    assert_eq!(t.read("a/b.js"), b"b\n");
}

#[test]
fn an_ignored_file_in_place_of_a_folder_is_left_alone() {
    let t = TempRepo::new();
    t.write("a.js", "a\n");
    t.write("out/b.js", "b\n");
    t.commit_all("init");
    t.write(".gitignore", "/out\n");
    let repo = Repo::open(t.path()).unwrap();
    let snap = take(&repo);
    std::fs::remove_dir_all(t.file("out")).unwrap();
    t.write("out", "mine\n");
    t.write("a.js", "agent\n");
    let p = plan(&repo, &snap, &["a.js", "out"]).unwrap();
    let report = restore::apply(&repo, &p, false).unwrap();
    assert_eq!(report.skipped, ["out/b.js"]);
    assert_eq!(t.read("a.js"), b"a\n");
    assert_eq!(t.read("out"), b"mine\n");
}

/// Only on a disk that ignores case are both names one file.
#[test]
fn another_case_never_loses_the_file() {
    let t = TempRepo::new();
    t.write("Foo.js", "old\n");
    t.commit_all("init");
    let repo = Repo::open(t.path()).unwrap();
    let snap = take(&repo);
    t.git(&["mv", "Foo.js", "foo.js"]);
    t.write("foo.js", "agent\n");
    let ignores_case = t.exists("FOO.JS");
    let p = plan(&repo, &snap, &[]).unwrap();
    let report = restore::apply(&repo, &p, true).unwrap();
    if ignores_case {
        assert_eq!(report.skipped, ["Foo.js", "foo.js"]);
        assert_eq!(t.read("foo.js"), b"agent\n");
        let only = plan(&repo, &snap, &["foo.js"]).unwrap();
        assert!(matches!(&only.actions[..], [Action::Skip { .. }]));
    } else {
        assert_eq!(t.read("Foo.js"), b"old\n");
        assert!(!t.exists("foo.js"));
    }
}

#[test]
fn a_file_that_became_an_empty_folder_does_not_stop_snapshots() {
    let t = TempRepo::new();
    t.write("a", "file\n");
    t.commit_all("init");
    let repo = Repo::open(t.path()).unwrap();
    let snap = take(&repo);
    std::fs::remove_file(t.file("a")).unwrap();
    std::fs::create_dir(t.file("a")).unwrap();
    let p = plan(&repo, &snap, &[]).unwrap();
    assert!(matches!(&p.actions[..], [Action::Skip { .. }]));
}

#[test]
fn a_submodule_is_still_refused() {
    let t = TempRepo::new();
    t.write("a", "a");
    t.commit_all("init");
    let head = t.git(&["rev-parse", "HEAD"]);
    let entry = format!("160000,{},sub", head.trim());
    t.git(&["update-index", "--add", "--cacheinfo", &entry]);
    std::fs::create_dir(t.file("sub")).unwrap();
    let repo = Repo::open(t.path()).unwrap();
    assert!(snapshot::create(&repo, None).is_err());
}

#[test]
fn two_tracked_names_for_one_file_do_not_stop_a_restore() {
    let t = TempRepo::new();
    t.write("Foo.js", "x\n");
    t.commit_all("init");
    if !t.exists("FOO.JS") {
        return; // Two files here, nothing special.
    }
    let blob = t.git(&["rev-parse", "HEAD:Foo.js"]);
    let entry = format!("100644,{},foo.js", blob.trim());
    t.git(&[
        "-c",
        "core.ignorecase=false",
        "update-index",
        "--add",
        "--cacheinfo",
        &entry,
    ]);
    let repo = Repo::open(t.path()).unwrap();
    let snap = take(&repo);
    std::fs::remove_file(t.file("Foo.js")).unwrap();
    let p = plan(&repo, &snap, &[]).unwrap();
    assert_eq!(p.actions.len(), 2);
    let report = restore::apply(&repo, &p, false).unwrap();
    assert_eq!(
        (report.written, &report.skipped[..]),
        (1, &["foo.js".to_owned()][..])
    );
    assert_eq!(t.read("Foo.js"), b"x\n");
}
