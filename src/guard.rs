use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::diff::{self, Change};
use crate::error::{Error, Result};
use crate::snapshot::{self, Snapshot};
use crate::store::Repo;

#[derive(Debug, Serialize)]
pub struct GuardReport {
    pub guard_id: String,
    pub before: Snapshot,
    pub after: Snapshot,
    pub changes: Vec<Change>,
    pub exit_code: i32,
    pub outcome: crate::process::Outcome,
}

const GUARD_ENV: &str = "SAW_GUARD_ID";

#[derive(Serialize, serde::Deserialize)]
struct Manifest {
    guard_id: String,
    before: String,
    after: Option<String>,
}

fn check_dir(path: &Path) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() || crate::doctor::is_link(&meta) {
        return Err(io::Error::other("unsafe guard directory"));
    }
    Ok(())
}

fn guard_dir(repo: &Repo, id: &str) -> io::Result<PathBuf> {
    if !id
        .strip_prefix('g')
        .is_some_and(|n| n.parse::<u128>().is_ok_and(|v| v.to_string() == n))
    {
        return Err(io::Error::other("invalid guard id"));
    }
    check_dir(repo.saw_dir())?;
    let guards = repo.saw_dir().join("guards");
    check_dir(&guards)?;
    Ok(guards.join(id))
}

impl Manifest {
    fn start(repo: &Repo, before: &Snapshot) -> io::Result<(Self, File)> {
        check_dir(repo.saw_dir())?;
        let guards = repo.saw_dir().join("guards");
        match fs::create_dir(&guards) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        let mut serial = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        loop {
            let guard_id = format!("g{serial}");
            let dir = guard_dir(repo, &guard_id)?;
            match fs::create_dir(&dir) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    serial += 1;
                    continue;
                }
                result => result?,
            }
            // Lock before the manifest exists, so a readable unfinished
            // manifest with a free lock always means an abandoned guard.
            let active = File::create_new(dir.join("active.lock"))?;
            active.try_lock().map_err(io::Error::from)?;
            let manifest = Self {
                guard_id,
                before: before.id.clone(),
                after: None,
            };
            manifest.save(repo)?;
            return Ok((manifest, active));
        }
    }

    fn save(&self, repo: &Repo) -> io::Result<()> {
        // The child may have replaced a directory while it ran.
        let dir = guard_dir(repo, &self.guard_id)?;
        check_dir(&dir)?;
        let temp = dir.join("guard.tmp");
        File::create_new(&temp)?.write_all(&serde_json::to_vec(self)?)?;
        fs::rename(temp, dir.join("guard.json"))
    }
}

fn regular_file(path: &Path) -> Option<File> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || crate::doctor::is_link(&meta) {
        return None;
    }
    File::open(path).ok()
}

fn object_id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Reads and validates one manifest. Anything unexpected is `None`, never a
/// guess: wrong ID, links, oversize files or malformed object IDs.
fn read_manifest(repo: &Repo, id: &str) -> Option<Manifest> {
    let dir = guard_dir(repo, id).ok()?;
    check_dir(&dir).ok()?;
    let file = regular_file(&dir.join("guard.json"))?;
    let mut data = Vec::new();
    file.take(1025).read_to_end(&mut data).ok()?;
    if data.len() > 1024 {
        return None;
    }
    let manifest: Manifest = serde_json::from_slice(&data).ok()?;
    let after_ok = manifest.after.as_deref().is_none_or(object_id);
    (manifest.guard_id == id && object_id(&manifest.before) && after_ok).then_some(manifest)
}

/// What a guard recorded: its before snapshot and, once it finished, its
/// after snapshot.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GuardRecord {
    pub guard_id: String,
    pub before: String,
    pub after: Option<String>,
}

pub fn guard_record(repo: &Repo, id: &str) -> Option<GuardRecord> {
    read_manifest(repo, id).map(|m| GuardRecord {
        guard_id: m.guard_id,
        before: m.before,
        after: m.after,
    })
}

/// IDs of every guard directory with a valid name, oldest first. Readability
/// of each manifest is checked separately by `guard_record`.
pub fn guard_ids(repo: &Repo) -> Vec<String> {
    let guards = repo.saw_dir().join("guards");
    if check_dir(repo.saw_dir()).is_err() || check_dir(&guards).is_err() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&guards) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|id| guard_dir(repo, id).is_ok())
        .collect();
    // `g<nanoseconds>`: numeric order is creation order.
    ids.sort_by_key(|id| id[1..].parse::<u128>().unwrap_or(0));
    ids
}

/// True while the guard process holds its active lock. Shared probes never
/// block one another, even on an abandoned manifest.
fn lock_held(repo: &Repo, id: &str) -> bool {
    let Some(lock) = guard_dir(repo, id)
        .ok()
        .and_then(|dir| regular_file(&dir.join("active.lock")))
    else {
        return false;
    };
    matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock))
}

/// The guard's record and whether its command is still running, from one
/// manifest read. The lock is probed first: `execute` saves the finished
/// manifest before releasing the lock, so an unfinished record read after
/// the lock was seen free belongs to a guard that will never finish.
pub(crate) fn guard_status(repo: &Repo, id: &str) -> Option<(GuardRecord, bool)> {
    let held = lock_held(repo, id);
    let record = guard_record(repo, id)?;
    let running = held && record.after.is_none();
    Some((record, running))
}

fn active_guard(repo: &Repo, id: &str) -> Option<String> {
    match guard_status(repo, id)? {
        (record, true) => Some(record.guard_id),
        _ => None,
    }
}

pub(crate) fn current_guard_id(repo: &Repo) -> Option<String> {
    active_guard(repo, &std::env::var(GUARD_ENV).ok()?)
}

const BEFORE: &str = "saw snapshot: guard before";
const AFTER: &str = "saw snapshot: guard after";

/// True when `s` is a guard's before snapshot (by message; manifests alone
/// are not trusted for pairing).
pub(crate) fn is_guard_before(s: &Snapshot) -> bool {
    s.message == BEFORE
}

/// True when `after` is the after snapshot that names `before` as its
/// before snapshot, the same link `last_session` relies on.
pub(crate) fn is_guard_pair(before: &Snapshot, after: &Snapshot) -> bool {
    is_guard_before(before) && linked_before(after) == Some(before.id.as_str())
}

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
    let _lock = crate::lock::Lock::acquire(repo.saw_dir())?;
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
    let (mut manifest, active) = Manifest::start(repo, &before).map_err(|e| {
        failure(
            "guard manifest",
            None,
            Error::io("starting guard manifest", e),
        )
    })?;
    cmd.args(args)
        .current_dir(cwd)
        .env(GUARD_ENV, &manifest.guard_id);
    if json {
        cmd.stdout(std::io::stderr());
    }
    let status = crate::process::Managed::spawn(&mut cmd)
        .map_err(|e| failure("spawn", None, e))?
        .wait_guard(limit)
        .map_err(|e| failure("wait", None, e))?;
    // `active` stays locked until the finished manifest is saved (or until
    // an early return drops it), so readers never see a released lock with
    // an unfinished manifest for a guard that is still finishing.
    let after = crate::workspace::failpoint("guard-after")
        .and_then(|()| snapshot::create(repo, Some(&format!("guard after {}", before.id))))
        .map_err(|e| failure("after snapshot", Some(status), e))?
        .snapshot;
    manifest.after = Some(after.id.clone());
    manifest.save(repo).map_err(|e| {
        failure(
            "guard manifest",
            Some(status),
            Error::io("finishing guard manifest", e),
        )
    })?;
    drop(active);
    let changes = diff::diff_trees(repo.git(), &before.tree, &after.tree)
        .map_err(|e| failure("diff", Some(status), e))?;
    Ok(GuardReport {
        guard_id: manifest.guard_id,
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
    fn public_guard_respects_repo_lock() {
        let t = crate::race::common::TempRepo::new();
        let repo = Repo::open(t.path()).unwrap();
        let _lock = crate::lock::Lock::acquire(repo.saw_dir()).unwrap();
        assert!(matches!(
            run(&repo, t.path(), &["unused-command".into()]),
            Err(Error::LockHeld(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn signal_still_records_changed_file() {
        let t = crate::race::common::TempRepo::new();
        t.write("a", "before");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let command = ["sh", "-c", "echo after > a; kill -TERM $$"].map(String::from);
        let report = run(&repo, t.path(), &command).unwrap();
        assert_eq!(report.exit_code, 128 + libc::SIGTERM);
        assert!(report.changes.iter().any(|change| change.path == "a"));
        assert_eq!(
            linked_before(&report.after),
            Some(report.before.id.as_str())
        );
    }

    #[test]
    fn live_ids_are_scoped_and_expire_even_without_after() {
        let t = crate::race::common::TempRepo::new();
        t.write("a", "1");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let nested = t.path().join("nested");
        fs::create_dir(&nested).unwrap();
        let child = Repo::open(&nested).unwrap();
        let other = crate::race::common::TempRepo::new();
        let before = snapshot::create(&repo, Some("guard before"))
            .unwrap()
            .snapshot;
        let (a, lease) = Manifest::start(&repo, &before).unwrap();
        let (b, _lease) = Manifest::start(&repo, &before).unwrap();
        assert_ne!(a.guard_id, b.guard_id);
        assert_eq!(active_guard(&child, &a.guard_id), Some(a.guard_id.clone()));
        assert_eq!(
            active_guard(&Repo::open(other.path()).unwrap(), &a.guard_id),
            None
        );
        for bad in ["g", "g01", "g../lock", "g1/../../x", "g1\\x", "g1:stream"] {
            assert!(guard_dir(&repo, bad).is_err());
        }
        drop(lease);
        assert_eq!(active_guard(&repo, &a.guard_id), None);
        assert_eq!(active_guard(&repo, &b.guard_id), Some(b.guard_id.clone()));
    }

    #[test]
    fn status_comes_from_one_record_and_finished_beats_held_lock() {
        let t = crate::race::common::TempRepo::new();
        t.write("a", "1");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let before = snapshot::create(&repo, Some("guard before"))
            .unwrap()
            .snapshot;
        let (mut m, lease) = Manifest::start(&repo, &before).unwrap();
        let (record, running) = guard_status(&repo, &m.guard_id).unwrap();
        assert!(running && record.after.is_none());

        // The window `execute` now has: manifest finished, lock not yet
        // released. It must read as finished, never as running.
        m.after = Some(before.id.clone());
        m.save(&repo).unwrap();
        let (record, running) = guard_status(&repo, &m.guard_id).unwrap();
        assert!(!running && record.after.is_some());
        drop(lease);
        assert!(!guard_status(&repo, &m.guard_id).unwrap().1);
    }

    #[test]
    fn guard_pairs_need_matching_messages() {
        let t = crate::race::common::TempRepo::new();
        t.write("a", "1");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let r = run(&repo, t.path(), &["git".into(), "--version".into()]).unwrap();
        assert!(is_guard_before(&r.before) && is_guard_pair(&r.before, &r.after));
        assert!(!is_guard_pair(&r.after, &r.before), "swapped");
        assert!(!is_guard_before(&r.after));
        t.write("a", "2");
        let manual = snapshot::create(&repo, None).unwrap().snapshot;
        assert!(!is_guard_pair(&manual, &r.after) && !is_guard_pair(&r.before, &manual));
    }

    #[test]
    fn after_failure_still_releases_lock() {
        let t = crate::race::common::TempRepo::new();
        t.write("a", "base");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        crate::workspace::arm_failpoint("guard-after");
        let command = ["git".to_string(), "--version".to_string()];
        assert!(execute(&repo, t.path(), &command, None, true).is_err());
        let id = guard_ids(&repo).pop().unwrap();
        let (record, running) = guard_status(&repo, &id).unwrap();
        assert!(record.after.is_none() && !running);
    }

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
        let dir = fs::read_dir(repo.saw_dir().join("guards"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let manifest: Manifest =
            serde_json::from_reader(File::open(dir.join("guard.json")).unwrap()).unwrap();
        assert_eq!(manifest.before, r.before.id);
        assert_eq!(manifest.after.as_ref(), Some(&r.after.id));
        assert_eq!(active_guard(&repo, &manifest.guard_id), None);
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
