use std::path::Path;
use std::process::Command;

use serde::Serialize;

use crate::diff::{self, Change};
use crate::error::{Error, Result};
use crate::snapshot::{self, Snapshot};
use crate::store::Repo;

#[derive(Debug, Serialize)]
pub struct GuardReport {
    pub before: Snapshot,
    pub after: Snapshot,
    pub changes: Vec<Change>,
    pub exit_code: i32,
    pub outcome: crate::process::Outcome,
}

/// Snapshots, runs `command` in `cwd` with inherited stdio, snapshots again.
pub fn run(repo: &Repo, cwd: &Path, command: &[String]) -> Result<GuardReport> {
    run_with_timeout(repo, cwd, command, None)
}
pub fn run_with_timeout(
    repo: &Repo,
    cwd: &Path,
    command: &[String],
    limit: Option<std::time::Duration>,
) -> Result<GuardReport> {
    execute(repo, cwd, command, limit, false)
}

pub(crate) fn execute(
    repo: &Repo,
    cwd: &Path,
    command: &[String],
    limit: Option<std::time::Duration>,
    json: bool,
) -> Result<GuardReport> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| Error::Usage("guard needs a command after --".into()))?;
    let before = snapshot::create(repo, Some("guard before"))
        .map_err(|source| Error::Guard {
            stage: "before snapshot",
            context: "command not started".into(),
            source: Box::new(source),
        })?
        .snapshot;

    eprintln!("Recovery snapshot: {}", before.id);
    let failure = |stage, outcome: Option<crate::process::Outcome>, source| Error::Guard {
        stage,
        context: format!(
            "recovery {}; {}",
            before.id,
            outcome.map_or_else(
                || "command outcome unavailable".to_string(),
                |s| format!("command {s:?}, exit {}", s.code())
            )
        ),
        source: Box::new(source),
    };
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd);
    if json {
        cmd.stdout(std::io::stderr());
    }
    let status = crate::process::Managed::spawn(&mut cmd)
        .map_err(|e| failure("spawn", None, e))?
        .wait(limit)
        .map_err(|e| failure("wait", None, e))?;
    let after = crate::workspace::failpoint("guard-after")
        .and_then(|()| snapshot::create(repo, Some("guard after")))
        .map_err(|e| failure("after snapshot", Some(status), e))?
        .snapshot;
    let changes = diff::diff_trees(repo.git(), &before.tree, &after.tree)
        .map_err(|e| failure("diff", Some(status), e))?;
    Ok(GuardReport {
        before,
        after,
        changes,
        exit_code: status.code(),
        outcome: status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn after_capture_failure_keeps_recovery_id_and_child_exit() {
        let t = crate::race::common::TempRepo::new();
        t.write("a", "base");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let command: Vec<String> = ["git", "rev-parse", "--verify", "-q", "does-not-exist"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        crate::workspace::arm_failpoint("guard-after");
        let err = execute(&repo, t.path(), &command, None, true).unwrap_err();
        assert_eq!(err.exit_code(), 70);
        let msg = err.to_string();
        let snaps = snapshot::list(&repo).unwrap();
        assert_eq!(snaps.len(), 1, "only the recovery snapshot exists");
        assert!(msg.contains(snaps[0].id.as_str()), "{msg}");
        assert!(msg.contains("after snapshot"), "{msg}");
        assert!(msg.contains("exit 1"), "{msg}");
    }
}
