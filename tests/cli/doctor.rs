use crate::common::TempRepo;
use crate::helpers::{run, stdout};
use serde_json::Value;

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
