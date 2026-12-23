//! `restore <id> <paths>`: folders, messages, and the commands a preview gives.

use crate::common::TempRepo;
use crate::helpers::{run, stdout};
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};

/// Like `run`, in a folder of the repository.
fn run_below(t: &TempRepo, folder: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_saw-my-agent"))
        .args(args)
        .current_dir(folder)
        .env("GIT_CEILING_DIRECTORIES", t.path().parent().unwrap())
        .output()
        .unwrap()
}

fn after_an_agent() -> TempRepo {
    let t = TempRepo::new();
    t.write("a.js", "a\n");
    t.write("my web/b.js", "b\n");
    t.commit_all("init");
    assert!(run(t.path(), &["snapshot"]).status.success());
    t.write("a.js", "agent\n");
    t.write("my web/b.js", "agent\n");
    t.write("my web/new.js", "new\n");
    t
}

/// The arguments of a printed command; only single quotes are understood.
fn arguments(line: &str) -> Vec<String> {
    let command = line.split_once("saw-my-agent ").unwrap().1;
    let mut args = vec![String::new()];
    let mut quoted = false;
    for c in command.chars() {
        match c {
            '\'' => quoted = !quoted,
            ' ' if !quoted => args.push(String::new()),
            c => args.last_mut().unwrap().push(c),
        }
    }
    args
}

#[test]
fn the_preview_gives_commands_that_work() {
    let t = after_an_agent();
    let web = t.file("my web");
    // Typed in a subfolder, so `.` is that folder.
    let preview = stdout(&run_below(&t, &web, &["restore", "latest", "."]));
    assert!(preview.contains("only my web (dry run"), "{preview}");
    assert!(preview.contains("overwrite  my web/b.js"), "{preview}");
    assert!(!preview.contains("a.js"), "{preview}");
    assert_eq!(t.read("my web/b.js"), b"agent\n", "only a preview");

    let line = preview
        .lines()
        .find(|l| l.starts_with("to also delete new:"));
    let args = arguments(line.unwrap());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_below(&t, &web, &args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout(&out).contains("the chosen paths match the snapshot"));
    assert_eq!(t.read("my web/b.js"), b"b\n");
    assert!(!t.exists("my web/new.js"));
    assert_eq!(t.read("a.js"), b"agent\n");
}

#[test]
fn a_path_with_a_space_is_quoted() {
    let t = after_an_agent();
    let preview = stdout(&run(
        t.path(),
        &["restore", "latest", "my web/b.js", "a.js"],
    ));
    assert!(!preview.contains("to also delete new:"), "{preview}");
    let line = preview
        .lines()
        .find(|l| l.starts_with("to apply:"))
        .unwrap();
    assert!(line.contains("'my web/b.js' a.js --apply"), "{line}");
    let args = arguments(line);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    assert!(run(t.path(), &args).status.success());
    assert_eq!(t.read("my web/b.js"), b"b\n");
    assert_eq!(t.read("a.js"), b"a\n");
    assert!(t.exists("my web/new.js"));
}

#[test]
fn wrong_paths_are_usage_errors() {
    let t = after_an_agent();
    for path in ["nope.js", "../x", ".git/config", ""] {
        let out = run(t.path(), &["restore", "latest", "a.js", path, "--apply"]);
        assert_eq!(out.status.code(), Some(2), "{path}");
    }
    assert_eq!(t.read("a.js"), b"agent\n");
}

#[test]
fn json_names_paths_only_when_given() {
    let t = after_an_agent();
    let read =
        |args: &[&str]| -> Value { serde_json::from_slice(&run(t.path(), args).stdout).unwrap() };
    assert!(
        read(&["--json", "restore", "latest"])
            .get("paths")
            .is_none()
    );
    let plan = read(&["--json", "restore", "latest", "./a.js"]);
    assert_eq!(plan["paths"], serde_json::json!(["a.js"]));
    assert_eq!(plan["actions"].as_array().unwrap().len(), 1);
}

#[test]
fn a_name_that_shells_read_differently_is_not_printed_as_a_command() {
    let t = after_an_agent();
    for name in ["it's.js", "it\u{2019}s.js"] {
        t.write(name, "x");
        let preview = stdout(&run(t.path(), &["restore", "latest", name]));
        assert!(preview.contains("run the same command with --apply"));
        assert!(!preview.contains("saw-my-agent restore"), "{preview}");
    }
    t.write("-d.js", "x");
    let preview = stdout(&run(t.path(), &["restore", "latest", "--", "-d.js"]));
    assert!(preview.contains("run the same command with --apply"));
}

#[cfg(windows)]
#[test]
fn an_absolute_path_may_be_written_in_another_case() {
    let t = after_an_agent();
    let folder = t.path().display().to_string().to_uppercase();
    let plan = run(t.path(), &["restore", "latest", &format!("{folder}\\a.js")]);
    assert!(stdout(&plan).contains("only a.js"), "{plan:?}");
}
