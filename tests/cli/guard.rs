#[cfg(unix)]
use std::process::Command;

use crate::common::TempRepo;
use crate::helpers::{run, stdout};
use serde_json::Value;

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
