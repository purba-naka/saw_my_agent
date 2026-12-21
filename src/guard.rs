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

const BEFORE: &str = "saw snapshot: guard before";
const AFTER: &str = "saw snapshot: guard after";

/// The most recent guard session. `after` is `None` when the session did not
/// finish (crash, closed terminal), so only the recovery point is known.
#[derive(Debug, Serialize)]
pub struct Session {
    pub before: Snapshot,
    pub after: Option<Snapshot>,
}

/// The before snapshot an after snapshot names (`guard after <id>`); `None`
/// for snapshots written before the link existed.
fn linked_before(after: &Snapshot) -> Option<&str> {
    after.message.strip_prefix(AFTER)?.strip_prefix(' ')
}

/// Finds the latest guard session from snapshot messages (the command itself
/// is never stored). The newest snapshot is exact (latest pointer), but
/// older ones are ordered by whole seconds, so pairing relies on the after
/// snapshot naming its before; unlinked (old) afters pair with the next
/// older before.
pub fn last_session(repo: &Repo) -> Result<Option<Session>> {
    let all = snapshot::list(repo)?;
    let mut legacy_after: Option<&Snapshot> = None;
    for s in &all {
        if s.message.starts_with(AFTER) {
            match linked_before(s) {
                Some(id) => {
                    let before = all.iter().find(|b| b.id == id && b.message == BEFORE);
                    if let Some(before) = before {
                        return Ok(Some(Session {
                            before: before.clone(),
                            after: Some(s.clone()),
                        }));
                    }
                }
                None if s.message == AFTER && legacy_after.is_none() => legacy_after = Some(s),
                None => {}
            }
        } else if s.message == BEFORE {
            let linked = all
                .iter()
                .find(|a| linked_before(a) == Some(s.id.as_str()))
                .or(legacy_after);
            return Ok(Some(Session {
                before: s.clone(),
                after: linked.cloned(),
            }));
        }
    }
    Ok(None)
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
        .and_then(|()| snapshot::create(repo, Some(&format!("guard after {}", before.id))))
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
    fn last_session_pairs_before_and_after() {
        let t = crate::race::common::TempRepo::new();
        t.write("a", "1");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        assert!(last_session(&repo).unwrap().is_none(), "no guard yet");

        snapshot::create(&repo, Some("manual")).unwrap();
        assert!(
            last_session(&repo).unwrap().is_none(),
            "manual snapshots are not sessions"
        );

        let cmd = ["git".to_string(), "--version".to_string()];
        let r = run(&repo, t.path(), &cmd).unwrap();
        let s = last_session(&repo).unwrap().unwrap();
        assert_eq!(s.before.id, r.before.id);
        assert_eq!(s.after.unwrap().id, r.after.id);

        // A session that never finished: only its before snapshot exists.
        // Different content, so it cannot be byte-identical (same commit id)
        // to the earlier before snapshot taken within the same second.
        t.write("a", "2");
        let orphan = snapshot::create(&repo, Some("guard before"))
            .unwrap()
            .snapshot;
        let s = last_session(&repo).unwrap().unwrap();
        assert_eq!(s.before.id, orphan.id);
        assert!(s.after.is_none());
    }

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
