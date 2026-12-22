use std::fs;

use serde_json::{Value, json};

#[cfg(unix)]
use super::super::settings::settings_bytes;
use super::super::settings::{edit_hooks, replace_settings};
use super::*;
use crate::error::Error;

#[cfg(unix)]
#[test]
fn linked_settings_directory_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(other.path(), dir.path().join(".claude")).unwrap();
    assert!(settings_bytes(&dir.path().join(".claude/settings.local.json")).is_err());
    assert!(!other.path().join("settings.local.json").exists());
}

#[test]
fn install_creates_merges_and_is_idempotent() {
    let dir = crate::race::common::TempRepo::new();
    let repo = Repo::open(dir.path()).unwrap();
    let path = dir.path().join(".claude/settings.local.json");
    assert!(change_hook(&repo, false, true).unwrap().applied);
    assert_eq!(change_hook(&repo, false, true).unwrap().changed, 0);
    let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        v["hooks"]["PostToolUse"][0]["hooks"][0]["command"],
        HOOK_COMMAND
    );
    assert_eq!(
        v["hooks"]["PostToolUseFailure"].as_array().unwrap().len(),
        1
    );

    fs::write(
        &path,
        r#"{"permissions":{"allow":["Bash(ls)"]},"hooks":{"PostToolUse":[{"matcher":"Edit","hooks":[{"type":"command","command":"fmt.sh"}]}],"Stop":[]}}"#,
    )
    .unwrap();
    assert!(change_hook(&repo, false, true).unwrap().backup.is_some());
    let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        v["permissions"]["allow"][0], "Bash(ls)",
        "other settings kept"
    );
    assert_eq!(v["hooks"]["Stop"], json!([]));
    let post = v["hooks"]["PostToolUse"].as_array().unwrap();
    assert_eq!(post.len(), 2, "existing hook kept, ours added");
    assert_eq!(post[0]["hooks"][0]["command"], "fmt.sh");
    assert_eq!(change_hook(&repo, false, true).unwrap().changed, 0);
}

#[test]
fn uninstall_refuses_locked_or_readonly_settings() {
    let t = crate::race::common::TempRepo::new();
    let repo = Repo::open(t.path()).unwrap();
    change_hook(&repo, false, true).unwrap();
    let file = t.path().join(".claude/settings.local.json");
    let original = fs::read(&file).unwrap();
    let lock = crate::lock::Lock::acquire(repo.saw_dir()).unwrap();
    assert!(change_hook(&repo, true, true).is_err());
    drop(lock);
    let permissions = fs::metadata(&file).unwrap().permissions();
    let mut readonly = permissions.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&file, readonly).unwrap();
    let result = change_hook(&repo, true, true);
    fs::set_permissions(&file, permissions).unwrap();
    assert!(result.is_err());
    assert_eq!(fs::read(&file).unwrap(), original);
    let backup = change_hook(&repo, true, true).unwrap().backup.unwrap();
    let current = fs::read(&file).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&current).unwrap(),
        json!({})
    );
    replace_settings(&file, Some(&current), &fs::read(backup).unwrap()).unwrap();
    assert_eq!(fs::read(&file).unwrap(), original);
}

#[test]
fn settings_replacement_rejects_concurrent_edits_and_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.local.json");
    fs::write(&path, b"newer").unwrap();
    assert!(replace_settings(&path, Some(b"old"), b"replacement").is_err());
    assert!(replace_settings(&path, None, b"replacement").is_err());
    assert_eq!(fs::read(&path).unwrap(), b"newer");
    let mut config = hook_config(false);
    let groups = config["hooks"]["PostToolUse"].as_array_mut().unwrap();
    groups.push(groups[0].clone());
    assert!(edit_hooks(&mut config, true, HOOK_COMMAND).is_err());
}

#[test]
fn install_refuses_unreadable_settings_and_leaves_them_alone() {
    let dir = crate::race::common::TempRepo::new();
    let repo = Repo::open(dir.path()).unwrap();
    let path = dir.path().join(".claude/settings.local.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    for bad in [
        "{not json",
        "[1,2]",
        r#"{"hooks":[]}"#,
        r#"{"hooks":{"PostToolUse":{}}}"#,
    ] {
        fs::write(&path, bad).unwrap();
        assert!(
            matches!(change_hook(&repo, false, true), Err(Error::Operational(_))),
            "{bad}"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            bad,
            "file must not change"
        );
    }
}
