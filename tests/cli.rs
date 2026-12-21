mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::TempRepo;
use serde_json::Value;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_saw-my-agent"))
        .args(args)
        .current_dir(dir)
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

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
fn guard_recovers_files_deleted_by_a_shell_command() {
    let t = TempRepo::new();
    t.write("tracked.txt", "t");
    t.commit_all("init");
    t.write("scratch/notes.txt", "uncommitted notes\n");
    t.write("untracked.txt", "u\n");

    let out = run(t.path(), &["--json", "guard", "--", "git", "clean", "-fdq"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!t.exists("untracked.txt") && !t.exists("scratch/notes.txt"));
    let v: Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["changes"].as_array().unwrap().len(), 2);
    let before = v["before"]["id"].as_str().unwrap().to_string();

    let dry = run(t.path(), &["restore", &before]);
    assert!(dry.status.success());
    assert!(!t.exists("untracked.txt"), "dry run must not modify files");
    assert!(stdout(&dry).contains("dry run"));

    let out = run(t.path(), &["restore", &before, "--apply"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(t.read("untracked.txt"), b"u\n");
    assert_eq!(t.read("scratch/notes.txt"), b"uncommitted notes\n");
    assert!(stdout(&out).contains("verified"));
}

#[test]
fn show_without_id_summarises_the_last_guard_session() {
    let t = TempRepo::new();
    t.write("a.txt", "a\n");
    t.commit_all("init");
    let none = run(t.path(), &["show"]);
    assert!(none.status.success());
    assert!(stdout(&none).contains("No guard session yet"));

    // The command run under guard edits b.txt, whose existing line holds a
    // terminal escape sequence that must not reach the terminal raw.
    t.write("b.txt", "# \u{1b}[31mred\n");
    let out = run(
        t.path(),
        &[
            "guard", "--", "git", "config", "--file", "b.txt", "core.x", "y",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = t.user_state();

    let s = stdout(&run(t.path(), &["show"]));
    assert!(s.contains("Last guard session"), "{s}");
    assert!(
        s.contains("1 file(s) changed: 1 modified, 0 created, 0 deleted"),
        "{s}"
    );
    assert!(
        s.contains("M  b.txt") && s.contains("saw-my-agent show --patch"),
        "{s}"
    );

    let p = stdout(&run(t.path(), &["show", "--patch"]));
    assert!(p.contains("+\tx = y"), "{p}");
    assert!(p.contains("\\u{1b}[31mred"), "escape shown as text: {p}");
    assert!(!p.contains('\u{1b}'), "raw ESC reached the terminal");

    let j: Value = serde_json::from_str(&stdout(&run(t.path(), &["--json", "show"]))).unwrap();
    assert_eq!(j["changes"].as_array().unwrap().len(), 1);
    assert!(j["session"]["after"]["id"].is_string());
    assert_eq!(state, t.user_state(), "show must not change anything");
}

#[test]
fn guard_passes_through_the_wrapped_exit_code() {
    let t = TempRepo::new();
    t.write("a", "1");
    let out = run(
        t.path(),
        &[
            "guard",
            "--",
            "git",
            "rev-parse",
            "--verify",
            "does-not-exist",
        ],
    );
    assert_eq!(out.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&out.stderr).contains("guard: before snap"));
}

#[test]
fn guard_json_keeps_child_output_off_stdout() {
    let t = TempRepo::new();
    t.write("a", "1");
    let out = run(t.path(), &["--json", "guard", "--", "git", "--version"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_str(&stdout(&out)).expect("stdout must be one JSON document");
    assert!(v["before"]["id"].is_string());
    assert!(String::from_utf8_lossy(&out.stderr).contains("git version"));
}

#[test]
fn guard_internal_failure_exits_70_with_recovery_id() {
    let t = TempRepo::new();
    t.write("a", "1");
    let out = run(t.path(), &["guard", "--", "saw-no-such-program-xyz"]);
    assert_eq!(out.status.code(), Some(70));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("guard spawn") || err.contains("guard"),
        "{err}"
    );
    assert!(err.contains("Recovery snapshot"), "{err}");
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
fn doctor_reports_environment_as_json() {
    let t = TempRepo::new();
    let out = run(t.path(), &["--json", "doctor"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert!(
        v.as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "git" && c["level"] == "ok")
    );
}

#[test]
fn race_and_adopt_preserve_dirty_workspace() {
    let t = TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    t.write("a", "dirty");
    let args = [
        "--json",
        "race",
        "--agent",
        "mock:pass",
        "--agent",
        "mock:fail",
        "--prompt",
        "secret",
        "--check",
        "git status --short",
    ];
    let o = run(t.path(), &args);
    assert_eq!(o.status.code(), Some(1), "{:?}", o);
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["attempts"][0]["check"], true, "{o:?}");
    assert_eq!(v["attempts"][1]["status"], "failed");
    assert_eq!(run(t.path(), &["--json", "compare"]).stdout, o.stdout);
    let target = format!("{}/1", v["id"].as_str().unwrap());
    assert!(
        run(t.path(), &["adopt", &target, "--branch", "winner"])
            .status
            .success()
    );
    assert_eq!(t.git(&["show", "winner:mock-result.txt"]), "mock:pass");
    assert_eq!(t.git(&["show", "winner:a"]), "base");
    assert_eq!(
        t.git(&["rev-parse", "winner^"]),
        t.git(&["rev-parse", "HEAD"])
    );
    assert_eq!(t.read("a"), b"dirty");
    assert!(!t.exists("mock-result.txt"));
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
fn guard_timeout_returns_124_and_keeps_recovery_snapshot() {
    let t = TempRepo::new();
    t.write("a", "before");
    #[cfg(windows)]
    let cmd = ["cmd.exe", "/D", "/C", "ping -n 30 127.0.0.1"];
    #[cfg(unix)]
    let cmd = ["sh", "-c", "sleep 30", "guard-fixture"];
    let mut args = vec!["guard", "--timeout", "1", "--"];
    args.extend(cmd);
    let start = std::time::Instant::now();
    let out = run(t.path(), &args);
    assert_eq!(out.status.code(), Some(124), "{out:?}");
    assert!(start.elapsed() < std::time::Duration::from_secs(10));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Recovery snapshot:"));
}

#[test]
fn race_records_setup_timeout() {
    let t = TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    #[cfg(windows)]
    let script = "ping -n 30 127.0.0.1";
    #[cfg(unix)]
    let script = "sleep 30";
    let out = run(
        t.path(),
        &[
            "--json",
            "race",
            "--timeout",
            "1",
            "--setup",
            script,
            "--agent",
            "mock:pass",
            "--agent",
            "mock:pass",
            "--prompt",
            "test",
        ],
    );
    assert_eq!(out.status.code(), Some(124), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["attempts"][0]["status"], "timed_out");
    assert_eq!(run(t.path(), &["--json", "compare"]).stdout, out.stdout);
}

#[test]
fn guard_timeout_stops_a_writing_descendant() {
    let t = TempRepo::new();
    t.write("seed", "base");
    #[cfg(windows)]
    let cmd = [
        "powershell.exe",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "Start-Sleep -Milliseconds 300; $job = Start-Process -FilePath powershell.exe -ArgumentList '-NoProfile -NonInteractive -File worker.ps1' -NoNewWindow -PassThru; $job.WaitForExit()",
    ];
    #[cfg(windows)]
    t.write(
        "worker.ps1",
        "1..100 | ForEach-Object { Add-Content heartbeat tick; Start-Sleep -Milliseconds 100 }",
    );
    #[cfg(unix)]
    let cmd = [
        "sh",
        "-c",
        "sleep 1; sh -c 'while true; do printf tick >> heartbeat; sleep 0.1; done' & wait",
    ];
    let mut args = vec!["guard", "--timeout", "4", "--"];
    args.extend(cmd);
    let out = run(t.path(), &args);
    assert_eq!(out.status.code(), Some(124), "{out:?}");
    let before = t.read("heartbeat");
    assert!(!before.is_empty());
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(t.read("heartbeat"), before, "descendant kept writing");
    assert!(
        run(t.path(), &["snapshot"]).status.success(),
        "lock not released"
    );
}

#[cfg(unix)]
#[test]
fn ctrl_c_stops_writing_descendant_and_releases_lock() {
    use std::{
        thread,
        time::{Duration, Instant},
    };
    let t = TempRepo::new();
    t.write("seed", "base");
    let mut child = Command::new(env!("CARGO_BIN_EXE_saw-my-agent"))
        .current_dir(t.path())
        .args([
            "guard",
            "--timeout",
            "15",
            "--",
            "sh",
            "-c",
            "sh -c 'while true; do printf tick >> heartbeat; sleep 0.1; done' & wait",
        ])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !t.exists("heartbeat") && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    if !t.exists("heartbeat") {
        let _ = child.wait();
        panic!("fixture did not start");
    }
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    assert_eq!(child.wait().unwrap().code(), Some(130));
    let before = t.read("heartbeat");
    thread::sleep(Duration::from_millis(300));
    assert_eq!(before, t.read("heartbeat"));
    assert!(run(t.path(), &["snapshot"]).status.success());
}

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

fn interrupted_id() -> String {
    format!(
        "r{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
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
fn race_does_not_inherit_an_unrelated_git_index() {
    let repo = TempRepo::new();
    repo.write("attempt-only", "tracked");
    repo.commit_all("base");
    let other = TempRepo::new();
    other.write("unrelated", "tracked");
    other.commit_all("other");
    let before = other.user_state();
    let probe = "git ls-files --error-unmatch -- attempt-only";
    let temp = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_saw-my-agent"))
        .current_dir(repo.path())
        .env("TEMP", temp.path())
        .env("TMP", temp.path())
        .env("TMPDIR", temp.path())
        .env("GIT_DIR", other.file(".git"))
        .env("GIT_WORK_TREE", other.path())
        .env("GIT_INDEX_FILE", other.file(".git/index"))
        .args([
            "--json",
            "race",
            "--agent",
            "mock:pass",
            "--agent",
            "mock:pass",
            "--setup",
            probe,
            "--check",
            probe,
            "--prompt",
            "test",
        ])
        .output()
        .unwrap();
    assert_eq!(other.user_state(), before);
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    for index in 0..2 {
        assert_eq!(report["attempts"][index]["check"], true);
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

/// Probes agent executables: run isolated with PATH restricted to git only.
#[test]
#[ignore = "run with PATH restricted to git (doctor probes claude/maki)"]
fn doctor_outside_repository_fails_with_json_fail_level() {
    let dir = tempfile::tempdir().unwrap();
    let out = run(dir.path(), &["--json", "doctor"]);
    assert_eq!(out.status.code(), Some(2));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let repo = v
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "repository")
        .unwrap();
    assert_eq!(repo["level"], "fail");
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

#[cfg(unix)]
fn pgrep(pat: &str) -> Option<bool> {
    Command::new("pgrep")
        .args(["-f", pat])
        .output()
        .ok()
        .map(|o| o.status.success())
}

/// Real SIGINT to the CLI pid while the race's setup command runs. (A signal
/// before the race starts is covered deterministically by
/// `race_honours_cancellation_from_enclosing_scope` in src/race.rs.)
#[cfg(unix)]
#[test]
fn race_sigint_during_setup_cancels_cleanly() {
    use std::time::{Duration, Instant};
    let t = TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    t.write("a", "dirty");
    let before = t.user_state();
    let head = t.git(&["rev-parse", "HEAD"]);
    let marker = interrupted_id();
    // The trailing command keeps the shell (which carries the marker in its
    // argv) alive next to `sleep`, so pgrep can see the setup stage itself
    // rather than matching the CLI's own arguments.
    let setup = format!("sleep 30; echo {marker}");
    let shell = format!("^sh -c sleep 30; echo {marker}");
    let mut child = Command::new(env!("CARGO_BIN_EXE_saw-my-agent"))
        .args(["race", "--prompt", "p"])
        .args(["--agent", "mock:pass", "--agent", "mock:pass"])
        .args(["--setup", &setup])
        .current_dir(t.path())
        .env("GIT_CEILING_DIRECTORIES", t.path().parent().unwrap())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match pgrep(&shell) {
                Some(true) => break,
                None => {
                    eprintln!("skipping: pgrep unavailable");
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                Some(false) => {}
            }
            assert!(Instant::now() < deadline, "setup never started");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let k = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(k.success());
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("race did not exit within 10s of SIGINT");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(130));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(pgrep(&shell), Some(false), "setup shell still alive");
    assert!(
        run(t.path(), &["snapshot"]).status.success(),
        "lock not released"
    );
    assert_eq!(head, t.git(&["rev-parse", "HEAD"]));
    assert_eq!(before, t.user_state());
    let runs = t.path().join(".git/saw/runs");
    let records: Vec<String> = std::fs::read_dir(&runs)
        .into_iter()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.ok()?.path().join("run.json")).ok())
        .collect();
    assert!(records.len() <= 1, "expected at most one run record");
    if let Some(r) = records.first() {
        let v: Value = serde_json::from_str(r).unwrap();
        for a in v["attempts"].as_array().unwrap() {
            assert_eq!(a["status"], "interrupted", "{r}");
        }
    }
}

#[test]
fn race_rejects_permission_mode_that_looks_like_a_flag() {
    let t = TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    let before = t.user_state();
    for bad in ["--yolo", "accept Edits", ""] {
        let out = run(
            t.path(),
            &[
                "race",
                "--prompt",
                "p",
                "--agent",
                "mock:pass",
                "--agent",
                "mock:pass",
                &format!("--permission-mode={bad}"),
            ],
        );
        assert_eq!(out.status.code(), Some(2), "{bad:?}");
    }
    assert!(!t.exists(".git/saw/runs"), "nothing may start");
    assert_eq!(before, t.user_state());
    let ok = run(
        t.path(),
        &[
            "race",
            "--prompt",
            "p",
            "--agent",
            "mock:pass",
            "--agent",
            "mock:pass",
            "--permission-mode",
            "acceptEdits",
        ],
    );
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let _ = run(t.path(), &["clean", "--apply", "--older-than", "0"]);
}

fn run_with_stdin(dir: &Path, args: &[&str], input: &[u8]) -> Output {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_saw-my-agent"))
        .args(args)
        .current_dir(dir)
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn retention_requires_a_current_preview_and_preserves_evidence() {
    let t = TempRepo::new();
    let query = |args: &[&str]| -> Value {
        let out = run(t.path(), args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    assert_eq!(query(&["--json", "activity", "--storage"])["logs"], 0);
    assert!(!t.path().join(".git/saw").exists());
    let data = concat!(
        r#"{"v":2,"event":"SessionStart","session_id":"old","ts_ms":1}"#,
        "\n",
        r#"{"v":2,"event":"SessionEnd","session_id":"old","ts_ms":2}"#,
        "\n"
    );
    t.write(".git/saw/activity/old.jsonl", data);
    t.write(".git/saw/activity/old.owner", "old");
    t.write(".git/saw/activity/foreign.jsonl", data);
    let plan = query(&["--json", "activity", "--prune-days", "30"]);
    assert_eq!(plan["eligible"], serde_json::json!(["old"]));
    assert_eq!(t.read(".git/saw/activity/old.jsonl"), data.as_bytes());
    let token = plan["preview_token"].as_str().unwrap();
    assert!(
        !run(t.path(), &["activity", "--prune-days", "30", "--apply"])
            .status
            .success()
    );
    let applied = query(&[
        "--json",
        "activity",
        "--prune-days",
        "30",
        "--apply",
        "--expected",
        token,
    ]);
    assert_eq!(applied["freed_bytes"], 0);
    assert_eq!(
        t.read(&format!(".git/saw/activity/quarantine/{token}/old.jsonl")),
        data.as_bytes()
    );
    assert_eq!(t.read(".git/saw/activity/foreign.jsonl"), data.as_bytes());
}

#[test]
fn hook_routing_ignores_other_repos_partial_local_and_pending_recovery() {
    let t = TempRepo::new();
    let other = TempRepo::new();
    let send = |args: &[&str], v: Value| {
        let out = run_with_stdin(t.path(), args, v.to_string().as_bytes());
        assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
    };
    let event = |name: &str, cwd: &Path| serde_json::json!({"session_id":"route","hook_event_name":name,"cwd":cwd,"tool_name":"Read","tool_use_id":"c1","tool_input":{"file_path":"PRIVATE"}});
    send(&["hook"], event("PreToolUse", other.path()));
    assert!(!t.path().join(".git/saw/activity").exists());
    assert!(!other.path().join(".git/saw/activity").exists());

    let mut local: Value =
        serde_json::from_slice(&run(t.path(), &["hook", "--print-config"]).stdout).unwrap();
    for name in [
        "SessionStart",
        "SessionEnd",
        "SubagentStart",
        "SubagentStop",
        "PreToolUse",
    ] {
        local["hooks"].as_object_mut().unwrap().remove(name);
    }
    t.write(".claude/settings.local.json", local.to_string());
    send(&["hook", "--global"], event("SessionStart", t.path()));
    send(&["hook", "--global"], event("PostToolUse", t.path()));
    let log = String::from_utf8(t.read(".git/saw/activity/route.jsonl")).unwrap();
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(log.contains("SessionStart") && !log.contains("PRIVATE"));

    t.write(".git/saw/activity/quarantine/pending/manifest", "{}");
    send(&["hook"], event("PostToolUse", t.path()));
    assert_eq!(
        String::from_utf8(t.read(".git/saw/activity/route.jsonl")).unwrap(),
        log
    );
}

#[test]
fn guard_runs_without_hooks_are_listed_once_with_their_changes() {
    let t = TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let exe = env!("CARGO_BIN_EXE_saw-my-agent");
    let out = run(
        t.path(),
        &[
            "guard",
            "--",
            "git",
            "config",
            "--file=made.txt",
            "a.b",
            "c",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = br#"{"session_id":"hooked","hook_event_name":"PostToolUse","tool_name":"Read","tool_use_id":"c1","tool_input":{}}"#;
    let out = run_with_stdin(t.path(), &["guard", "--", exe, "hook"], payload);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let sessions: Value =
        serde_json::from_slice(&run(t.path(), &["--json", "activity"]).stdout).unwrap();
    let labels: Vec<&str> = sessions
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels.len(), 2, "{labels:?}");
    assert!(labels.contains(&"hook hooked"));
    let guard = sessions
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source"] == "guard")
        .unwrap();
    assert_eq!(guard["entries"].as_array().unwrap().len(), 0);
    assert!(guard["label"].as_str().unwrap().starts_with("guard g"));
    let text = stdout(&run(t.path(), &["activity", "--text", "guard"]));
    assert!(
        text.contains("guard g") && !text.contains("hooked"),
        "{text}"
    );
    assert!(!text.contains("made.txt"), "no Git work without --changes");

    let text = stdout(&run(
        t.path(),
        &["activity", "--text", "--changes", "guard"],
    ));
    assert!(
        text.contains("A  made.txt") && text.contains("Undo (preview first)"),
        "{text}"
    );
    assert!(!text.contains("b = c"), "patches only with --expand");
    let text = stdout(&run(
        t.path(),
        &["activity", "--text", "--changes", "--expand", "guard"],
    ));
    assert!(text.contains("+\tb = c"), "{text}");
    let hooked = stdout(&run(
        t.path(),
        &["activity", "--text", "--changes", "hooked"],
    ));
    assert!(
        hooked.contains("Changes (guard g") && hooked.contains("0 file(s)"),
        "{hooked}"
    );

    let json: Value =
        serde_json::from_slice(&run(t.path(), &["--json", "activity", "--changes"]).stdout)
            .unwrap();
    let guard = json
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source"] == "guard")
        .unwrap();
    assert_eq!(guard["changes"][0]["changes"][0]["path"], "made.txt");
    assert!(guard["changes"][0]["note"].is_null());
    let plain: Value =
        serde_json::from_slice(&run(t.path(), &["--json", "activity"]).stdout).unwrap();
    assert!(
        plain[0].get("changes").is_none(),
        "JSON shape unchanged without --changes"
    );
}

#[test]
fn agent_calls_keep_only_the_launched_agent_id_and_status() {
    let t = TempRepo::new();
    let send = |v: Value| {
        let out = run_with_stdin(t.path(), &["hook"], v.to_string().as_bytes());
        assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
    };
    let agent = |event: &str, response: Value| serde_json::json!({"session_id":"tree","hook_event_name":event,"tool_name":"Agent","tool_use_id":"toolu_a","tool_input":{"description":"look","prompt":"PRIVATE-PROMPT"},"tool_response":response});
    t.write(".git/saw/recording-mode", "metadata");
    send(agent("PreToolUse", Value::Null));
    send(
        serde_json::json!({"session_id":"tree","hook_event_name":"SubagentStart","agent_id":"a46bf4c5e4edcc","agent_type":"general-purpose"}),
    );
    send(
        serde_json::json!({"session_id":"tree","hook_event_name":"PostToolUse","tool_name":"Read","tool_use_id":"toolu_r","agent_id":"a46bf4c5e4edcc","agent_type":"general-purpose","tool_input":{"file_path":"x"},"tool_response":"PRIVATE-FILE"}),
    );
    send(agent(
        "PostToolUse",
        serde_json::json!({"status":"completed","agentId":"a46bf4c5e4edcc","content":[{"type":"text","text":"PRIVATE-OUTPUT"}],"totalTokens":12,"resolvedModel":"m"}),
    ));
    let raw = String::from_utf8(t.read(".git/saw/activity/tree.jsonl")).unwrap();
    assert!(!raw.contains("PRIVATE"), "{raw}");
    let s: Value =
        serde_json::from_slice(&run(t.path(), &["--json", "activity", "tree"]).stdout).unwrap();
    let calls = s[0]["entries"].as_array().unwrap();
    let launcher = calls.iter().find(|c| c["tool"] == "Agent").unwrap();
    assert_eq!(launcher["launched_agent"], "a46bf4c5e4edcc");
    assert_eq!(launcher["launch"], "completed");
    assert!(launcher["input"].is_null(), "metadata mode keeps no input");
    let text = stdout(&run(t.path(), &["activity", "--text", "tree"]));
    assert!(text.contains("→ subagent a46bf4c5"), "{text}");

    send(agent(
        "PostToolUse",
        serde_json::json!({"status":"weird","agentId":"../../x"}),
    ));
    let raw = String::from_utf8(t.read(".git/saw/activity/tree.jsonl")).unwrap();
    let last: Value = serde_json::from_str(raw.lines().last().unwrap()).unwrap();
    assert!(
        last.get("launched_agent").is_none() && last.get("launch").is_none(),
        "{last}"
    );
}

#[test]
fn lifecycle_fixture_pairs_calls_and_preserves_legacy_records() {
    let t = TempRepo::new();
    let send = |line: &str| {
        let result = run_with_stdin(t.path(), &["hook"], line.as_bytes());
        assert!(result.status.success() && result.stdout.is_empty() && result.stderr.is_empty());
    };
    let fixture = [
        r#"{"session_id":"life","hook_event_name":"SessionStart","system":"PRIVATE","transcript_path":"PRIVATE"}"#,
        r#"{"session_id":"life","hook_event_name":"SubagentStart","agent_id":"a","agent_type":"Explore"}"#,
        r#"{"session_id":"life","hook_event_name":"PreToolUse","agent_id":"a","tool_use_id":"id_1","tool_name":"Read","tool_input":{"file_path":"a"}}"#,
        r#"{"session_id":"life","hook_event_name":"PostToolUse","agent_id":"a","tool_use_id":"id_1","tool_name":"Read","tool_response":"PRIVATE","duration_ms":21}"#,
        r#"{"session_id":"life","hook_event_name":"SubagentStop","agent_id":"a","last_assistant_message":"PRIVATE"}"#,
        r#"{"session_id":"life","hook_event_name":"PostToolUseFailure","tool_use_id":"id_2","tool_name":"Write","is_interrupt":true}"#,
        r#"{"session_id":"life","hook_event_name":"SessionEnd","reason":"PRIVATE"}"#,
    ];
    let session = || -> Value {
        let out = run(t.path(), &["--json", "activity", "life"]);
        serde_json::from_slice::<Value>(&out.stdout).unwrap()[0].clone()
    };
    for line in &fixture[..3] {
        send(line);
    }
    assert_eq!(session()["entries"][0]["state"], "running");
    send(fixture[3]);
    send(fixture[3]);
    send(fixture[2]);
    send(fixture[4]);
    send(fixture[5]);
    send(
        r#"{"session_id":"life","hook_event_name":"PreToolUse","tool_name":"Edit","tool_use_id":"id_3"}"#,
    );
    send(r#"{"session_id":"life","hook_event_name":"Future","secret":"PRIVATE"}"#);
    send(fixture[6]);
    let s = session();
    assert_eq!(s["entries"].as_array().unwrap().len(), 3);
    assert_eq!(s["entries"][0]["state"], "success");
    assert_eq!(s["entries"][0]["duration_ms"], 21);
    assert_eq!(s["entries"][1]["state"], "interrupted");
    assert_eq!(s["entries"][2]["state"], "unknown");
    assert_eq!(s["lifecycle"].as_array().unwrap().len(), 4);
    assert!(s["ended_ms"].is_number());
    let log = String::from_utf8(t.read(".git/saw/activity/life.jsonl")).unwrap();
    assert!(!log.contains("PRIVATE"));
    assert_eq!(t.read(".git/saw/activity/life.owner"), b"life");
    t.write(
        ".git/saw/activity/life.jsonl",
        format!(
            "{log}{}\n{}\n",
            r#"{"v":1,"ts_ms":10,"tool":"Old","input":{}}"#, r#"{"v":2,"event":"NewKind"}"#
        ),
    );
    assert_eq!(session()["entries"][3]["tool"], "Old");
    assert_eq!(session()["unreadable_lines"], 0);
}

#[test]
fn hook_policy_limits_new_records_before_export() {
    let t = TempRepo::new();
    let dir = t.path().join(".git/saw");
    std::fs::create_dir_all(&dir).unwrap();
    let payload = serde_json::json!({"session_id":"privacy","hook_event_name":"PostToolUseFailure","tool_name":"Read","tool_input":{"file_path":format!("SECRET-INPUT{}TAIL", "中".repeat(1200))},"error":"SECRET-ERROR","tool_response":"SECRET-OUTPUT","system":"SECRET-INIT"});
    let record = |mode: &str, env: &str| {
        use std::io::Write;
        std::fs::write(dir.join("recording-mode"), mode).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_saw-my-agent"))
            .current_dir(t.path())
            .arg("hook")
            .env("SAW_RECORDING_MODE", env)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    };
    for (mode, limit) in [
        ("off", "full"),
        ("full", "off"),
        ("broken", "full"),
        ("full", "bad"),
    ] {
        record(mode, limit);
    }
    assert!(!dir.join("activity").exists());
    record("metadata\r\n", "full");
    let path = dir.join("activity/privacy.jsonl");
    for output in [
        std::fs::read_to_string(&path).unwrap(),
        stdout(&run(t.path(), &["--json", "activity"])),
        stdout(&run(t.path(), &["activity", "--text", "--expand"])),
    ] {
        assert!(output.contains("Read") && !output.contains("SECRET-"));
    }
    record("full", "preview");
    record("full", "full");
    let raw = std::fs::read_to_string(path).unwrap();
    let entries: Vec<Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["ok"], false);
    assert!(entries[0]["input"].is_null());
    assert!(entries[1]["input"]["preview"].as_str().unwrap().len() <= 2048);
    assert!(!entries[1].to_string().contains("TAIL") && entries[1]["error"].is_null());
    assert_eq!(entries[2]["input"], payload["tool_input"]);
    assert_eq!(entries[2]["error"], "SECRET-ERROR");
    assert!(!raw.contains("SECRET-OUTPUT") && !raw.contains("SECRET-INIT"));
}

#[test]
fn hook_status_is_read_only_and_reports_scopes_independently() {
    let repo = TempRepo::new();
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("Claude Settings");
    let status = |cwd: &Path, flags: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_saw-my-agent"))
            .current_dir(cwd)
            .env("GIT_CEILING_DIRECTORIES", cwd.parent().unwrap())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("CLAUDE_CONFIG_DIR", &dir)
            .args(["hook", "--status"])
            .args(flags)
            .output()
            .unwrap()
    };
    let report = |cwd: &Path| {
        let out = status(cwd, &["--json"]);
        assert!(out.status.success());
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(
        report(repo.path()),
        serde_json::json!({"local":"absent","global":"absent"})
    );
    assert!(
        !dir.exists()
            && !repo.path().join(".claude").exists()
            && !repo.path().join(".git/saw").exists()
    );
    assert_eq!(report(home.path())["local"], "unavailable");
    let config = stdout(&run(repo.path(), &["hook", "--print-config"]));
    let gconfig = stdout(&run(repo.path(), &["hook", "--print-config", "--global"]));
    std::fs::create_dir(&dir).unwrap();
    let file = dir.join("settings.json");
    std::fs::write(&file, &config).unwrap();
    assert_eq!(report(repo.path())["global"], "wrong_scope");
    std::fs::write(&file, &gconfig).unwrap();
    assert_eq!(report(repo.path())["global"], "installed");
    repo.write(".claude/settings.local.json", &config);
    let out = status(repo.path(), &["--json", "--json-envelope"]);
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        envelope["data"],
        serde_json::json!({"local":"installed","global":"installed"})
    );
    let mut restricted: Value = serde_json::from_str(&gconfig).unwrap();
    restricted["hooks"]["PostToolUse"][0]["matcher"] = "Bash".into();
    std::fs::write(&file, restricted.to_string()).unwrap();
    assert_eq!(report(repo.path())["global"], "partial");
    restricted["hooks"]["PostToolUseFailure"][0]["hooks"][0]["command"] = "PRIVATE-COMMAND".into();
    std::fs::write(&file, restricted.to_string()).unwrap();
    let text = stdout(&status(repo.path(), &[]));
    assert!(text.contains("partial") && !text.contains("PRIVATE-COMMAND"));
    for bad in [
        "PRIVATE-COMMAND",
        r#"{"hooks":[]}"#,
        r#"{"hooks":{"PostToolUse":false}}"#,
    ] {
        std::fs::write(&file, bad).unwrap();
        let out = status(repo.path(), &["--json"]);
        assert_eq!(out.status.code(), Some(1));
        assert!(
            stdout(&out).contains("invalid")
                && !stdout(&out).contains("PRIVATE-COMMAND")
                && out.stderr.is_empty()
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), bad);
    }
    for flag in ["--install", "--print-config"] {
        assert_eq!(status(repo.path(), &[flag]).status.code(), Some(2));
    }
}

#[test]
fn global_hook_preview_apply_and_delivery_are_scoped() {
    use std::io::Write;
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("user settings");
    let file = config.join("settings.json");
    let repo = TempRepo::new();
    let cmd = |cwd: &Path| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_saw-my-agent"));
        c.current_dir(cwd)
            .env("CLAUDE_CONFIG_DIR", &config)
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("GIT_CEILING_DIRECTORIES", cwd.parent().unwrap())
            .env_remove("SAW_RACE_CHILD")
            .env_remove("SAW_RECORDING_MODE");
        c
    };
    let manage = |action: &str, apply: bool| {
        let mut c = cmd(home.path());
        c.args(["--json", "hook", action, "--global"]);
        if apply {
            c.arg("--apply");
        }
        let out = c.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(manage("--install", false)["applied"], false);
    assert!(!config.exists());
    std::fs::create_dir(&config).unwrap();
    let original = r#"{"model":"haiku"}"#;
    std::fs::write(&file, original).unwrap();
    let report = manage("--install", true);
    assert_eq!(
        std::fs::read_to_string(report["backup"].as_str().unwrap()).unwrap(),
        original
    );
    assert_eq!(manage("--install", true)["changed"], 0);
    let installed = std::fs::read_to_string(&file).unwrap();
    assert_eq!(installed.matches("saw-my-agent hook --global").count(), 7);
    let status = cmd(repo.path())
        .args(["--json", "hook", "--status"])
        .output()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&status.stdout).unwrap()["global"],
        "installed"
    );
    let log = repo.path().join(".git/saw/activity/global.jsonl");
    let deliver = |cwd: &Path, global: bool, race: bool| {
        let mut c = cmd(cwd);
        c.arg("hook");
        if global {
            c.arg("--global");
        }
        if race {
            c.env("SAW_RACE_CHILD", "1");
        }
        let mut child = c
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let v = serde_json::json!({"cwd":repo.path(),"session_id":"global","hook_event_name":"PostToolUseFailure","tool_name":"Read","tool_input":{"file_path":"SECRET-PATH"},"error":"SECRET-ERROR"});
        child
            .stdin
            .take()
            .unwrap()
            .write_all(v.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
    };
    deliver(home.path(), true, false);
    deliver(repo.path(), true, true);
    deliver(repo.path(), false, true);
    assert!(!log.exists());
    repo.write(".git/saw/recording-mode", "off");
    deliver(repo.path(), true, false);
    assert!(!log.exists());
    repo.write(".git/saw/recording-mode", "full");
    deliver(repo.path(), true, false);
    let data = std::fs::read_to_string(&log).unwrap();
    assert!(data.contains("Read") && !data.contains("SECRET-"));
    assert!(run(repo.path(), &["hook", "--install"]).status.success());
    deliver(repo.path(), true, false);
    deliver(repo.path(), false, false);
    let data = std::fs::read_to_string(log).unwrap();
    assert_eq!(data.lines().count(), 2);
    assert_eq!(data.matches("SECRET-PATH").count(), 1);
    assert_eq!(manage("--uninstall", false)["changed"], 7);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), installed);
    assert_eq!(manage("--uninstall", true)["applied"], true);
    assert_eq!(manage("--uninstall", true)["changed"], 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(file).unwrap()).unwrap(),
        serde_json::json!({"model":"haiku"})
    );
}

#[test]
fn hook_uninstall_previews_backs_up_and_preserves_other_handlers() {
    let t = TempRepo::new();
    let path = ".claude/settings.local.json";
    let preview = ["hook", "--uninstall"];
    let apply = ["--json", "hook", "--uninstall", "--apply"];
    assert!(run(t.path(), &preview).status.success());
    assert!(!t.path().join(".claude").exists());
    assert_eq!(run(t.path(), &["hook", "--apply"]).status.code(), Some(2));
    assert_eq!(
        run(t.path(), &["hook", "--uninstall", "--install"])
            .status
            .code(),
        Some(2)
    );
    let mut config: Value =
        serde_json::from_slice(&run(t.path(), &["hook", "--print-config"]).stdout).unwrap();
    let other = serde_json::json!({"type":"command","command":"PRIVATE-COMMAND"});
    config["model"] = "haiku".into();
    config["hooks"]["PostToolUse"][0]["hooks"]
        .as_array_mut()
        .unwrap()
        .push(other.clone());
    let original = config.to_string();
    t.write(path, &original);
    let out = run(t.path(), &preview);
    assert!(out.status.success() && stdout(&out).contains("--apply"));
    assert_eq!(t.read(path), original.as_bytes());
    assert!(!t.path().join(".git/saw").exists());
    let out = run(t.path(), &apply);
    assert!(out.status.success() && !stdout(&out).contains("PRIVATE-COMMAND"));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["changed"], 7);
    let backup = Path::new(report["backup"].as_str().unwrap());
    assert_eq!(std::fs::read(backup).unwrap(), original.as_bytes());
    let new = t.read(path);
    assert_eq!(
        serde_json::from_slice::<Value>(&new).unwrap(),
        serde_json::json!({"model":"haiku","hooks":{"PostToolUse":[{"hooks":[other]}]}})
    );
    let again: Value = serde_json::from_slice(&run(t.path(), &apply).stdout).unwrap();
    assert_eq!(again["changed"], 0);
    assert!(again["backup"].is_null());
    assert_eq!(t.read(path), new);
    config["hooks"]["PostToolUse"][0]["matcher"] = "Edit".into();
    t.write(path, config.to_string());
    assert_eq!(run(t.path(), &apply).status.code(), Some(1));
    assert_eq!(t.read(path), config.to_string().as_bytes());
}

#[test]
fn hook_install_adds_the_claude_hook_and_keeps_other_settings() {
    let t = TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let out = run(t.path(), &["hook", "--print-config"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(
        v["hooks"]["PostToolUse"][0]["hooks"][0]["command"],
        "saw-my-agent hook"
    );

    t.write(".claude/settings.local.json", "{\"model\":\"haiku\"}");
    let out = run(t.path(), &["hook", "--install"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&t.read(".claude/settings.local.json")).unwrap();
    assert_eq!(v["model"], "haiku");
    assert!(v["hooks"]["PostToolUseFailure"].is_array());
    assert!(stdout(&run(t.path(), &["hook", "--install"])).contains("already installed"));

    t.write(".claude/settings.local.json", "{broken");
    let out = run(t.path(), &["hook", "--install"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(t.read(".claude/settings.local.json"), b"{broken");
}

#[test]
fn hook_records_tool_calls_silently_even_while_guard_holds_the_lock() {
    let t = TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    assert!(run(t.path(), &["init"]).status.success());
    let _held = saw_my_agent::lock::Lock::acquire(&t.file(".git/saw")).unwrap();
    let payload = br#"{"session_id":"s-1","hook_event_name":"PostToolUse","tool_name":"Bash","tool_input":{"command":"npm test"},"tool_response":{"stdout":"TOP-SECRET-OUTPUT"},"duration_ms":12}"#;
    let out = run_with_stdin(t.path(), &["hook"], payload);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        out.stdout.is_empty() && out.stderr.is_empty(),
        "hook must be silent"
    );
    let failed = br#"{"session_id":"s-1","hook_event_name":"PostToolUseFailure","tool_name":"mcp__github__get_issue","tool_input":{"n":7},"error":"not found"}"#;
    assert_eq!(
        run_with_stdin(t.path(), &["hook"], failed).status.code(),
        Some(0)
    );
    for garbage in [&b"not json"[..], b"", b"{\"session_id\":\"../x\"}"] {
        let out = run_with_stdin(t.path(), &["hook"], garbage);
        assert_eq!(
            out.status.code(),
            Some(0),
            "a broken payload must never fail the agent"
        );
        assert!(out.stdout.is_empty());
    }
    let raw = String::from_utf8(t.read(".git/saw/activity/s-1.jsonl")).unwrap();
    assert!(!raw.contains("TOP-SECRET-OUTPUT"));
    assert_eq!(raw.lines().count(), 2);
    drop(_held);

    let text = stdout(&run(t.path(), &["activity", "--text"]));
    assert!(
        text.contains("hook s-1") && text.contains("2 call(s)"),
        "{text}"
    );
    assert!(
        text.contains("Bash  npm test") && text.contains("1 failed"),
        "{text}"
    );
    assert!(
        !text.contains("\"n\": 7"),
        "inputs hidden unless --expand: {text}"
    );
    let full = stdout(&run(t.path(), &["activity", "--text", "--expand"]));
    assert!(
        full.contains("\"n\": 7") && full.contains("error: not found"),
        "{full}"
    );
    assert!(
        stdout(&run(t.path(), &["activity", "--text", "nope"])).contains("No recorded activity")
    );
    let j: Value =
        serde_json::from_str(&stdout(&run(t.path(), &["--json", "activity", "s-1"]))).unwrap();
    assert_eq!(j[0]["entries"].as_array().unwrap().len(), 2);
}

#[test]
fn activity_without_data_explains_how_to_start() {
    let t = TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let out = run(t.path(), &["activity"]);
    assert!(out.status.success());
    assert!(stdout(&out).contains("hook --install"));
}

#[test]
fn hook_reads_oversized_payloads_to_the_end_and_still_records_them() {
    let t = TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let payload = format!(
        r#"{{"session_id":"big","hook_event_name":"PostToolUse","tool_name":"Write","tool_input":{{"content":"{}"}}}}"#,
        "x".repeat(5 * 1024 * 1024)
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_saw-my-agent"))
        .arg("hook")
        .current_dir(t.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    use std::io::Write;
    let mut stdin = child.stdin.take().unwrap();
    // A reader that quits early would make this write fail with a broken pipe.
    stdin
        .write_all(payload.as_bytes())
        .expect("hook must read the whole payload");
    drop(stdin);
    assert_eq!(child.wait().unwrap().code(), Some(0));
    let raw = String::from_utf8(t.read(".git/saw/activity/big.jsonl")).unwrap();
    assert!(
        raw.contains("\"_truncated\":true"),
        "stored with a preview only"
    );
    assert!(
        raw.len() < 8 * 1024,
        "stored line stays small: {}",
        raw.len()
    );
}
