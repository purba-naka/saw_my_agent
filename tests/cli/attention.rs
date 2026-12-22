//! `activity --attention` end to end: a guarded change with a recorded call.

use crate::common::TempRepo;
use crate::helpers::{run, run_with_stdin, stdout};
use serde_json::{Value, json};

const EXE: &str = env!("CARGO_BIN_EXE_saw-my-agent");

fn ok(t: &TempRepo, args: &[&str]) -> String {
    let out = run(t.path(), args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout(&out)
}

fn hook(t: &TempRepo, args: &[&str], tool: &str, input: Value) {
    let payload = json!({
        "session_id": "s1", "hook_event_name": "PostToolUse", "tool_name": tool,
        "tool_use_id": format!("c-{tool}"), "tool_input": input,
    });
    let out = run_with_stdin(t.path(), args, payload.to_string().as_bytes());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A guard whose command makes a change and then records `command` as the call
/// that made it. `change` is for Windows and for the others.
fn guarded(t: &TempRepo, change: [&str; 2], command: &str) {
    let (name, script) = if cfg!(windows) {
        ("go.cmd", format!("{} & \"{EXE}\" hook", change[0]))
    } else {
        ("go.sh", format!("{}; '{EXE}' hook", change[1]))
    };
    let path = t.path().join(name);
    std::fs::write(&path, script).unwrap();
    let path = path.to_str().unwrap();
    let args: Vec<&str> = if cfg!(windows) {
        vec!["guard", "--", "cmd", "/d", "/c", path]
    } else {
        vec!["guard", "--", "sh", path]
    };
    hook(t, &args, "Bash", json!({ "command": command }));
}

#[test]
fn a_moved_project_and_installed_packages_are_not_news() {
    let t = TempRepo::new();
    let manifest = r#"{"dependencies":{"a":"evil/a"},"scripts":{"postinstall":"x"}}"#;
    t.write("web/package.json", manifest);
    t.commit_all("base");
    guarded(
        &t,
        [
            "mkdir node_modules\\p & copy web\\package.json node_modules\\p >nul & move web app >nul",
            "mkdir -p node_modules/p; cp web/package.json node_modules/p; mv web app",
        ],
        "git mv web app",
    );
    let changes = ok(&t, &["activity", "--text", "--changes"]);
    assert!(changes.contains("app/package.json"), "{changes}");
    assert!(changes.contains("node_modules/p/package.json"), "{changes}");
    let text = ok(&t, &["activity", "--text", "--attention"]);
    assert!(text.contains("Attention: nothing found"), "{text}");
    assert!(
        text.contains("1 package file(s) inside node_modules"),
        "{text}"
    );
}

#[test]
fn attention_names_what_a_guarded_session_brought_in() {
    let t = TempRepo::new();
    t.write(
        "Cargo.lock",
        "[[package]]\nname = \"me\"\nversion = \"0.1.0\"\n",
    );
    t.commit_all("base");
    let lock = "[[package]]\nname = \"me\"\nversion = \"0.1.0\"\ndependencies = [\n \"evil\",\n]\n\n\
                [[package]]\nname = \"evil\"\nversion = \"1.0.0\"\n\
                source = \"git+https://user:SECRET@h.example/evil#abc\"\n";
    t.write("new.lock", lock);
    guarded(
        &t,
        ["copy /y new.lock Cargo.lock >nul", "cp new.lock Cargo.lock"],
        "cargo add evil --git https://h.example/evil",
    );

    let plain = ok(&t, &["activity", "--text"]);
    assert!(!plain.contains("Attention"), "{plain}");
    let text = ok(&t, &["activity", "--text", "--attention"]);
    assert!(text.starts_with(&plain), "calls come first: {text}");
    assert!(
        text.contains("Attention: 1 to check now, 1 to know"),
        "{text}"
    );
    assert!(
        text.contains("evil 1.0.0 (Cargo) comes from a Git repository: https://***@h.example/evil"),
        "{text}"
    );
    assert!(
        text.contains("Bash cargo add evil") && text.contains("in Cargo.lock"),
        "{text}"
    );
    assert!(!text.contains("SECRET"), "{text}");

    let found: Value =
        serde_json::from_str(&ok(&t, &["--json", "activity", "--attention"])).unwrap();
    assert!(found[0].get("insights").is_none() && found[0].get("changes").is_none());
    let findings = &found[0]["attention"]["findings"];
    assert_eq!(findings[0]["kind"], "package_origin");
    assert_eq!(findings[0]["level"], "check");
    assert_eq!(findings[0]["calls"], json!([0]));
    assert_eq!(findings[1]["kind"], "new_packages");
}

#[test]
fn a_quiet_session_says_what_was_not_checked() {
    let t = TempRepo::new();
    hook(&t, &["hook"], "Bash", json!({"command": "npm test"}));
    let text = ok(&t, &["activity", "--text", "--attention"]);
    assert!(text.contains("Attention: nothing found"), "{text}");
    assert!(text.contains("no finding does not mean safe"), "{text}");
    let refused = run(t.path(), &["activity", "--attention", "--storage"]);
    assert_eq!(refused.status.code(), Some(2));
}
