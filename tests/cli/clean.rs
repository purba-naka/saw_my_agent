use std::path::Path;

use crate::common;
use crate::common::TempRepo;
use crate::helpers::{interrupted_id, run, stdout};
use serde_json::Value;

#[test]
fn clean_dry_run_leaves_worktrees_and_apply_removes_only_verified_finished_ones() {
    let t = TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    let args = [
        "--json",
        "race",
        "--agent",
        "mock:pass",
        "--agent",
        "mock:pass",
        "--prompt",
        "x",
    ];
    let o = run(t.path(), &args);
    assert!(o.status.success(), "{o:?}");
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    let run_id = v["id"].as_str().unwrap();

    // dry run: nothing removed, both entries reported eligible.
    let preview = run(t.path(), &["--json", "clean"]);
    assert!(preview.status.success(), "{preview:?}");
    let report: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(report["applied"], false);
    let items = report["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(
        items
            .iter()
            .all(|i| i["eligible"] == true && i["removed"] == false)
    );

    // Tamper with one registry entry to point at a non-worktree path: must
    // never be removed, with or without --apply.
    let registry_dir = t.path().join(".git/saw/worktrees");
    let mangled_file = std::fs::read_dir(&registry_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut doc: Value = serde_json::from_slice(&std::fs::read(&mangled_file).unwrap()).unwrap();
    let fake = t.path().join("not-a-worktree");
    std::fs::create_dir(&fake).unwrap();
    doc["path"] = Value::String(fake.to_str().unwrap().to_owned());
    std::fs::write(&mangled_file, serde_json::to_vec(&doc).unwrap()).unwrap();

    let out = run(t.path(), &["--json", "clean", "--apply"]);
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let items = report["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let mismatched = items.iter().find(|i| i["status"] == "mismatched").unwrap();
    assert_eq!(mismatched["removed"], false);
    assert!(fake.exists(), "never touch a path we could not verify");
    let removed = items.iter().find(|i| i["removed"] == true).unwrap();
    assert_eq!(removed["run_id"], run_id);

    // The verified worktree directory is actually gone, and Git no longer
    // lists it.
    let gone_path = removed["path"].as_str().unwrap();
    assert!(!std::path::Path::new(gone_path).exists());
    let list = t.git(&["worktree", "list"]);
    assert!(!list.contains(gone_path));

    // Re-running clean again is idempotent: the removed entry is simply
    // gone, no errors.
    let again = run(t.path(), &["--json", "clean", "--apply"]);
    assert!(again.status.success(), "{again:?}");
    let report: Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(report["items"].as_array().unwrap().len(), 1);
}

#[test]
fn clean_rejects_redirects_and_reused_git_admin_paths() {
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
    let id = v["id"].as_str().unwrap();
    let d = t.path().join(".git/saw/worktrees");
    let file = d.join(format!("{id}-1.json"));
    let second = d.join(format!("{id}-2.json"));
    let mut doc: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let original = doc["path"].as_str().unwrap().to_owned();
    let other = std::env::temp_dir().join(format!("saw-{id}-2"));
    let user = t.path().join("user");
    t.git(&[
        "worktree",
        "add",
        "--detach",
        user.to_str().unwrap(),
        "HEAD",
    ]);
    std::fs::rename(&second, d.join("r33-2.json")).unwrap();
    let rejected = run(t.path(), &["clean", "--runs", "--apply"]);
    assert!(!rejected.status.success());
    assert!(t.file(".git/saw/runs").join(id).join("run.json").is_file());
    let check = || {
        for flags in [&["--json", "clean"][..], &["--json", "clean", "--apply"]] {
            let out = run(t.path(), flags);
            assert!(out.status.success(), "{out:?}");
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(report["items"].as_array().unwrap().len(), 1);
            assert_eq!(report["items"][0]["eligible"], false);
            assert_eq!(report["items"][0]["removed"], false);
        }
    };
    for path in [&user, &other] {
        doc["path"] = serde_json::json!(path);
        std::fs::write(&file, doc.to_string()).unwrap();
        check();
        assert!(path.join("a").exists());
    }
    doc["path"] = serde_json::json!(original);
    doc["schema_version"] = 1.into();
    std::fs::write(&file, doc.to_string()).unwrap();
    check();
    doc["schema_version"] = 2.into();
    std::fs::write(&file, doc.to_string()).unwrap();
    t.git(&["worktree", "remove", "--force", &original]);
    check();
    assert!(file.exists());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&user, &original).unwrap();
        check();
        std::fs::remove_file(&original).unwrap();
    }
    t.git(&["worktree", "add", "--detach", &original, "HEAD"]);
    check();
    assert!(Path::new(&original).join("a").exists());
    let repo = saw_my_agent::store::Repo::open(t.path()).unwrap();
    let outside = t.path().join(".git/saw/victim-1.json");
    for (bad, n) in [("../victim", 1), ("r34", 0), ("r35", 1)] {
        doc["run_id"] = bad.into();
        doc["attempt"] = n.into();
        std::fs::write(&file, doc.to_string()).unwrap();
        saw_my_agent::workspace::register(&repo, bad, n, &user, "HEAD");
        saw_my_agent::workspace::finish(&repo, id, 1);
        assert!(!d.join(format!("{bad}-{n}.json")).exists());
        let out = run(t.path(), &["--json", "clean", "--apply"]);
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["items"], serde_json::json!([]));
        assert!(!outside.exists());
    }
    for path in [original.as_str(), other.to_str().unwrap()] {
        t.git(&["worktree", "remove", "--force", path]);
    }
}

#[test]
fn clean_never_removes_an_interrupted_active_worktree() {
    let t = TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    assert!(run(t.path(), &["snapshot"]).status.success());
    let repo = saw_my_agent::store::Repo::open(t.path()).unwrap();
    let base = saw_my_agent::snapshot::resolve(&repo, "latest").unwrap();
    let id = interrupted_id();
    let wt = std::env::temp_dir().join(format!("saw-{id}-1"));
    t.git(&[
        "worktree",
        "add",
        "--detach",
        wt.to_str().unwrap(),
        &base.id,
    ]);
    saw_my_agent::workspace::register(&repo, &id, 1, &wt, &base.id);

    let doctor = run(t.path(), &["--json", "doctor"]);
    let checks: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let worktree_check = checks
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "worktrees")
        .unwrap();
    assert_eq!(worktree_check["level"], "warn");

    let out = run(t.path(), &["--json", "clean", "--apply"]);
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let item = &report["items"][0];
    assert_eq!(item["state"], "active");
    assert_eq!(item["eligible"], false);
    assert_eq!(item["removed"], false);
    assert!(
        wt.exists(),
        "an active (possibly crashed) run must never be cleaned"
    );
    t.git(&["worktree", "remove", "--force", wt.to_str().unwrap()]);
}

#[test]
fn clean_runs_removes_old_finished_runs_but_never_unreadable_or_active_ones() {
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

    // Too young: --older-than keeps it.
    let preview = run(
        t.path(),
        &["--json", "clean", "--runs", "--older-than", "1d"],
    );
    assert!(preview.status.success(), "{preview:?}");
    let report: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(report["items"][0]["eligible"], false);

    // No age filter: eligible, but dry run changes nothing.
    let preview = run(t.path(), &["--json", "clean", "--runs"]);
    let report: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(report["applied"], false);
    assert_eq!(report["items"][0]["eligible"], true);
    assert_eq!(report["items"][0]["removed"], false);
    assert!(
        t.path()
            .join(".git/saw/runs")
            .join(&run_id)
            .join("run.json")
            .exists()
    );

    // Apply removes the run's metadata directory and its refs.
    let has_ref = |t: &TempRepo| {
        !t.git(&["for-each-ref", &format!("refs/saw/runs/{run_id}")])
            .trim()
            .is_empty()
    };
    assert!(has_ref(&t), "run refs should exist before cleaning");
    let applied = run(t.path(), &["--json", "clean", "--runs", "--apply"]);
    assert!(applied.status.success(), "{applied:?}");
    let report: Value = serde_json::from_slice(&applied.stdout).unwrap();
    assert_eq!(report["items"][0]["removed"], true);
    assert!(!t.path().join(".git/saw/runs").join(&run_id).exists());
    assert!(!has_ref(&t), "run refs must be deleted too");

    // Idempotent: nothing left to clean the second time.
    let again = run(t.path(), &["--json", "clean", "--runs", "--apply"]);
    assert!(again.status.success(), "{again:?}");
    let report: Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(report["items"].as_array().unwrap().len(), 0);
}

#[test]
fn clean_runs_never_touches_a_run_with_an_active_worktree() {
    let t = TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    assert!(run(t.path(), &["snapshot"]).status.success());
    let repo = saw_my_agent::store::Repo::open(t.path()).unwrap();
    let base = saw_my_agent::snapshot::resolve(&repo, "latest").unwrap();
    let id = interrupted_id();
    let run_dir = t.path().join(".git/saw/runs").join(&id);
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(
        run_dir.join("run.json"),
        format!(
            r#"{{"schema_version":1,"id":"{id}","base":"{}","attempts":[]}}"#,
            base.id
        ),
    )
    .unwrap();
    let wt = std::env::temp_dir().join(format!("saw-{id}-1"));
    t.git(&[
        "worktree",
        "add",
        "--detach",
        wt.to_str().unwrap(),
        &base.id,
    ]);
    saw_my_agent::workspace::register(&repo, &id, 1, &wt, &base.id);

    let out = run(t.path(), &["--json", "clean", "--runs", "--apply"]);
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let item = &report["items"][0];
    assert_eq!(item["active_worktree"], true);
    assert_eq!(item["eligible"], false);
    assert_eq!(item["removed"], false);
    assert!(run_dir.join("run.json").exists());
    t.git(&["worktree", "remove", "--force", wt.to_str().unwrap()]);
}

// WS-004: an unreadable worktree registry must abort clean without removing anything.
#[test]
fn clean_with_unreadable_registry_removes_nothing_and_fails() {
    if common::running_as_root() {
        eprintln!("skipping: running as root bypasses permissions");
        return;
    }
    let t = TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    assert!(run(t.path(), &["snapshot"]).status.success());
    let repo = saw_my_agent::store::Repo::open(t.path()).unwrap();
    let base = saw_my_agent::snapshot::resolve(&repo, "latest").unwrap();
    let id = interrupted_id();
    let wt = std::env::temp_dir().join(format!("saw-{id}-1"));
    t.git(&[
        "worktree",
        "add",
        "--detach",
        wt.to_str().unwrap(),
        &base.id,
    ]);
    saw_my_agent::workspace::register(&repo, &id, 1, &wt, &base.id);
    saw_my_agent::workspace::finish(&repo, &id, 1);

    let registry = repo.saw_dir().join("worktrees");
    let out = {
        let _deny = common::DenyGuard::new(&registry);
        run(t.path(), &["clean", "--apply", "--older-than", "0"])
    };
    let still_there = wt.exists();
    let listed = t.git(&["worktree", "list", "--porcelain"]);
    t.git(&["worktree", "remove", "--force", wt.to_str().unwrap()]);
    assert!(still_there, "worktree removed despite unreadable registry");
    assert!(listed.contains(&format!("saw-{id}-1")));
    assert!(
        !out.status.success(),
        "clean must fail when registry is unreadable; stdout: {}",
        stdout(&out)
    );
    let err = String::from_utf8_lossy(&out.stderr).to_lowercase();
    assert!(err.contains("denied"), "unexpected failure reason: {err}");
}
