use crate::common::TempRepo;
use saw_my_agent::diff;
use saw_my_agent::snapshot;
use saw_my_agent::store::Repo;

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
