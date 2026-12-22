use std::path::Path;
use std::process::Command;

use crate::common::TempRepo;
use crate::helpers::{run, stdout};
use serde_json::Value;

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
