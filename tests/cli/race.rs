use std::process::Command;

use crate::common::TempRepo;
#[cfg(unix)]
use crate::helpers::interrupted_id;
use crate::helpers::run;
use serde_json::Value;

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
fn race_rejects_a_permission_mode_for_maki() {
    let t = TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    let mode = ["--permission-mode", "plan"];
    let agents = ["--agent", "mock:pass", "--agent", "maki:some/model"];
    let args = [&["race", "--prompt", "p"][..], &agents, &mode].concat();
    let out = run(t.path(), &args);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("permissions.toml"));
    assert!(!t.exists(".git/saw/runs"), "nothing may start");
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
