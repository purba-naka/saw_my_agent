use crate::common::TempRepo;
use crate::helpers::{run, stdout};
use serde_json::Value;

#[test]
fn outside_a_repository_exits_with_code_2() {
    let dir = tempfile::tempdir().unwrap();
    let out = run(dir.path(), &["snapshot"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not inside a git repository"));
}

#[test]
fn snapshot_then_log_in_human_and_json_form() {
    let t = TempRepo::new();
    t.write("a.txt", "hi");
    let out = run(t.path(), &["snapshot", "-m", "first try"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout(&out).starts_with("snap "));

    let out = run(t.path(), &["log"]);
    assert!(stdout(&out).contains("first try"));

    let out = run(t.path(), &["--json", "log"]);
    let v: Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert!(v[0]["id"].as_str().unwrap().len() >= 40);
}

#[test]
fn json_init_and_envelope_are_valid_documents() {
    let t = TempRepo::new();
    let out = run(t.path(), &["--json", "init"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["schema_version"], 1);
    assert!(v["state_dir"].is_string());

    let out = run(t.path(), &["--json", "--json-envelope", "log"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["schema_version"], 1);
    assert!(v["data"].is_array());

    assert_eq!(
        run(t.path(), &["--json-envelope", "init"]).status.code(),
        Some(2)
    );
}
#[test]
fn held_lock_makes_mutating_commands_exit_with_code_3() {
    let t = TempRepo::new();
    t.write("a", "1");
    assert!(run(t.path(), &["init"]).status.success());
    let _held = saw_my_agent::lock::Lock::acquire(&t.file(".git/saw")).unwrap();
    let out = run(t.path(), &["snapshot"]);
    assert_eq!(out.status.code(), Some(3));
}

#[test]
fn deleting_requires_matching_preview() {
    let t = TempRepo::new();
    t.write("keep", "v1");
    assert!(run(t.path(), &["snapshot"]).status.success());
    t.write("extra", "mine");
    let preview = run(t.path(), &["--json", "restore", "latest"]);
    let v: Value = serde_json::from_slice(&preview.stdout).unwrap();
    let tree = v["current_tree"].as_str().unwrap();
    let mut args = [
        "restore",
        "latest",
        "--apply",
        "--delete-new",
        "--expected-tree",
        tree,
    ];
    assert!(!run(t.path(), &args).status.success());
    assert!(t.exists("extra"));
    args[1] = v["snapshot"].as_str().unwrap();
    t.write("later", "edit");
    assert!(!run(t.path(), &args).status.success());
    assert!(t.exists("extra"));
    std::fs::remove_file(t.file("later")).unwrap();
    assert!(run(t.path(), &args).status.success());
    assert!(!t.exists("extra"));
}

#[test]
fn log_runs_lists_runs_and_flags_corrupt_records() {
    let t = TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    let o = run(
        t.path(),
        &[
            "--json",
            "race",
            "--agent",
            "mock:pass",
            "--agent",
            "mock:pass",
            "--prompt",
            "x",
        ],
    );
    assert!(o.status.success(), "{o:?}");
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    let run_id = v["id"].as_str().unwrap().to_owned();

    let listed = run(t.path(), &["--json", "log", "--runs"]);
    assert!(listed.status.success(), "{listed:?}");
    let items: Value = serde_json::from_slice(&listed.stdout).unwrap();
    let items = items.as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], run_id);
    assert_eq!(items[0]["readable"], true);
    assert_eq!(items[0]["attempts"], 2);
    assert!(items[0]["created_at_ms"].as_u64().unwrap() > 0);

    // Corrupt the run.json: listing must still succeed and flag it.
    let run_json = t
        .path()
        .join(".git/saw/runs")
        .join(&run_id)
        .join("run.json");
    std::fs::write(&run_json, b"{ not json").unwrap();
    let listed = run(t.path(), &["--json", "log", "--runs"]);
    assert!(listed.status.success(), "{listed:?}");
    let items: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(items[0]["readable"], false);

    // Plain `log` (snapshots) must be unaffected by --runs existing.
    assert!(run(t.path(), &["log"]).status.success());
}

#[test]
fn init_preserves_trailing_whitespace_in_git_paths() {
    let t = TempRepo::new();
    for name in ["work\u{a0}", "separate"] {
        let root = t.file(name);
        let meta = t.file("admin\u{a0}");
        let git_dir = if name == "separate" {
            t.git(&[
                "init",
                "-q",
                "--separate-git-dir",
                meta.to_str().unwrap(),
                name,
            ]);
            meta
        } else {
            t.git(&["init", "-q", name]);
            root.join(".git")
        };
        for _ in 0..2 {
            let output = run(&root, &["init"]);
            assert!(output.status.success(), "{output:?}");
            assert!(git_dir.join("saw").is_dir());
            assert!(!t.exists("admin"));
            assert!(!t.exists("work"));
        }
        let repo = saw_my_agent::store::Repo::open(&root).unwrap();
        assert_eq!(
            repo.root().canonicalize().unwrap(),
            root.canonicalize().unwrap()
        );
        assert_eq!(
            repo.git().git_dir().unwrap().canonicalize().unwrap(),
            git_dir.canonicalize().unwrap()
        );
        assert_eq!(
            repo.git()
                .git_path("entry\u{a0}")
                .unwrap()
                .file_name()
                .unwrap(),
            "entry\u{a0}"
        );
    }
}

#[test]
fn log_rejects_zero_limit() {
    let t = TempRepo::new();
    assert!(run(t.path(), &["snapshot"]).status.success());
    for args in [&["log", "-n", "0"][..], &["log", "--runs", "-n", "0"][..]] {
        let out = run(t.path(), args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(!stdout(&out).contains("no snapshots yet"));
    }
    let out = run(t.path(), &["log", "-n", "1"]);
    assert!(out.status.success());
    assert_eq!(stdout(&out).lines().count(), 1);
}
