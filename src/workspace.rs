//! Tracks worktrees created by `race` so they can be cleaned up later
//! without ever guessing: every removal is checked against both our own
//! registry and Git's own worktree list before anything is deleted.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{Error, Result, store::Repo};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Registered but the attempt has not finished (or the process
    /// handling it crashed before marking it finished).
    Active,
    /// The attempt concluded; the worktree is a candidate for cleanup.
    Finished,
}

/// Whether a registry entry's path is actually, verifiably, a worktree of
/// this repository right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The path exists, is listed by `git worktree list`, and is not the
    /// main worktree: safe to remove via Git.
    Verified,
    /// Nothing exists at the recorded path anymore; only the registry
    /// bookkeeping (and any stale Git administrative files) remain.
    Missing,
    /// The path exists but Git does not recognize it as this repository's
    /// worktree (for example, replaced by something else). Never touched.
    Mismatched,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    schema_version: u32,
    run_id: String,
    attempt: usize,
    path: PathBuf,
    base_snapshot: String,
    created_at_ms: u64,
    state: State,
}

#[derive(Debug, Clone, Serialize)]
pub struct CleanItem {
    pub run_id: String,
    pub attempt: usize,
    pub path: PathBuf,
    pub age_secs: u64,
    pub state: State,
    pub status: Status,
    /// True if this entry meets every condition for removal (finished,
    /// verified, old enough), independent of whether `--apply` was passed.
    pub eligible: bool,
    pub removed: bool,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CleanReport {
    pub applied: bool,
    pub items: Vec<CleanItem>,
}

fn dir(repo: &Repo) -> PathBuf {
    repo.saw_dir().join("worktrees")
}

fn invalid() -> Error {
    Error::Operational("invalid worktree registration".into())
}

fn file_name(run_id: &str, attempt: usize) -> Result<String> {
    if attempt == 0
        || !run_id
            .strip_prefix('r')
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(invalid());
    }
    Ok(format!("{run_id}-{attempt}.json"))
}

fn checked(path: &Path, directory: bool) -> Result<()> {
    let meta = fs::symlink_metadata(path).map_err(io)?;
    #[cfg(windows)]
    if std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0 {
        return Err(invalid());
    }
    if !(if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    }) {
        return Err(invalid());
    }
    Ok(())
}

fn registry(repo: &Repo) -> Result<PathBuf> {
    checked(repo.saw_dir(), true)?;
    let d = dir(repo);
    checked(&d, true)?;
    Ok(d)
}

fn load(path: &Path) -> Result<Entry> {
    checked(path, false)?;
    let entry: Entry = serde_json::from_slice(&fs::read(path).map_err(io)?)?;
    let name = file_name(&entry.run_id, entry.attempt)?;
    if path.file_name().and_then(|n| n.to_str()) != Some(&name)
        || !matches!(entry.schema_version, 1 | 2)
    {
        return Err(invalid());
    }
    Ok(entry)
}

fn managed_path(entry: &Entry) -> PathBuf {
    std::env::temp_dir().join(format!("saw-{}-{}", entry.run_id, entry.attempt))
}

fn binding(repo: &Repo, entry: &Entry) -> Result<(PathBuf, Vec<u8>)> {
    file_name(&entry.run_id, entry.attempt)?;
    let expected = managed_path(entry);
    if entry.schema_version != 2
        || !expected.is_absolute()
        || entry.path.as_os_str() != expected.as_os_str()
    {
        return Err(invalid());
    }
    checked(&expected, true)?;
    let canonical = fs::canonicalize(&expected).map_err(io)?;
    if canonical.starts_with(fs::canonicalize(repo.root()).map_err(io)?) {
        return Err(invalid());
    }
    let dot = expected.join(".git");
    checked(&dot, false)?;
    let pointer = fs::read_to_string(&dot).map_err(io)?;
    let admin = Path::new(
        pointer
            .strip_suffix('\n')
            .ok_or_else(invalid)?
            .strip_prefix("gitdir: ")
            .ok_or_else(invalid)?,
    );
    let admins = repo
        .saw_dir()
        .parent()
        .ok_or_else(invalid)?
        .join("worktrees");
    checked(&admins, true)?;
    checked(admin, true)?;
    let admin = fs::canonicalize(admin).map_err(io)?;
    if admin.parent() != Some(fs::canonicalize(admins).map_err(io)?.as_path()) {
        return Err(invalid());
    }
    let back = admin.join("gitdir");
    checked(&back, false)?;
    let target = fs::read_to_string(back).map_err(io)?;
    if fs::canonicalize(target.strip_suffix('\n').ok_or_else(invalid)?).map_err(io)?
        != canonical.join(".git")
    {
        return Err(invalid());
    }
    let bytes = serde_json::to_vec(&(entry, canonical, &admin))?;
    Ok((admin.join("saw-owner.json"), bytes))
}

fn verify(repo: &Repo, entry: &Entry) -> Result<PathBuf> {
    let (marker, bytes) = binding(repo, entry)?;
    checked(&marker, false)?;
    if fs::read(&marker).map_err(io)? != bytes {
        return Err(invalid());
    }
    Ok(marker)
}

#[cfg(test)]
thread_local! {
    static FAILPOINT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// Arms a one-shot failpoint for the current thread (tests only).
#[cfg(test)]
pub(crate) fn arm_failpoint(name: &'static str) {
    FAILPOINT.with(|f| f.set(Some(name)));
}

/// Test-only fault injection: fails once when `name` is armed on this
/// thread. Compiles to a no-op outside `cfg(test)`.
#[cfg(test)]
pub(crate) fn failpoint(name: &'static str) -> Result<()> {
    if FAILPOINT.with(|f| f.get()) == Some(name) {
        FAILPOINT.with(|f| f.set(None));
        return Err(Error::Operational(format!("failpoint {name}")));
    }
    Ok(())
}

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn failpoint(_name: &'static str) -> Result<()> {
    Ok(())
}

fn io(e: std::io::Error) -> Error {
    Error::io("worktree registry", e)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn persist(path: &Path, bytes: &[u8], create: bool) -> Result<()> {
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().ok_or_else(invalid)?).map_err(io)?;
    tmp.write_all(bytes)
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(io)?;
    if create {
        tmp.persist_noclobber(path)
    } else {
        tmp.persist(path)
    }
    .map_err(|e| io(e.error))?;
    Ok(())
}

/// Records that `path` was just created as a worktree for this attempt.
/// Best-effort: a failure here must not abort the attempt itself, it only
/// means `clean` will not know about this worktree later.
pub fn register(repo: &Repo, run_id: &str, attempt: usize, path: &Path, base_snapshot: &str) {
    let entry = Entry {
        schema_version: 2,
        run_id: run_id.to_owned(),
        attempt,
        path: path.to_owned(),
        base_snapshot: base_snapshot.to_owned(),
        created_at_ms: now_ms(),
        state: State::Active,
    };
    let result: Result<()> = (|| {
        let name = file_name(run_id, attempt)?;
        let (marker, bytes) = binding(repo, &entry)?;
        repo.ensure_saw_dir()?;
        checked(repo.saw_dir(), true)?;
        fs::create_dir_all(dir(repo)).map_err(io)?;
        let path = registry(repo)?.join(name);
        persist(&marker, &bytes, true)?;
        persist(&path, &serde_json::to_vec(&entry)?, true)
    })();
    if let Err(e) = result {
        eprintln!("Warning: could not register worktree for {run_id}/{attempt}: {e}");
    }
}

/// Marks a worktree as finished (the attempt concluded, whatever the
/// outcome). Only finished worktrees are ever eligible for cleanup.
pub fn finish(repo: &Repo, run_id: &str, attempt: usize) {
    let result: Result<()> = (|| {
        let name = file_name(run_id, attempt)?;
        let path = registry(repo)?.join(name);
        let mut entry = load(&path)?;
        let marker = verify(repo, &entry)?;
        entry.state = State::Finished;
        let (target, bytes) = binding(repo, &entry)?;
        if target != marker {
            return Err(invalid());
        }
        persist(&marker, &bytes, false)?;
        persist(&path, &serde_json::to_vec(&entry)?, false)
    })();
    if let Err(e) = result {
        eprintln!("Warning: could not finalize worktree registry for {run_id}/{attempt}: {e}");
    }
}

/// True if there is at least one registry entry still `Active`, which can
/// only happen if a previous `race` crashed before finishing an attempt
/// (the repository lock prevents a second legitimate concurrent race).
pub fn has_interrupted(repo: &Repo) -> bool {
    match load_all(repo, true) {
        Ok(entries) => entries.iter().any(|e| e.state == State::Active),
        Err(_) => true,
    }
}

/// True if any worktree registered for `run_id` is still `Active`, meaning
/// that run was never finished (its process likely crashed), so its
/// bookkeeping must not be treated as safe to clean up yet.
pub fn run_has_active_worktree(repo: &Repo, run_id: &str) -> Result<bool> {
    Ok(load_all(repo, true)?
        .iter()
        .any(|e| e.run_id == run_id && e.state == State::Active))
}

pub(crate) fn active_run_ids(repo: &Repo) -> Result<std::collections::HashSet<String>> {
    Ok(load_all(repo, true)?
        .into_iter()
        .filter(|entry| entry.state == State::Active)
        .map(|entry| entry.run_id)
        .collect())
}

fn load_all(repo: &Repo, require_complete: bool) -> Result<Vec<Entry>> {
    let d = dir(repo);
    if !d.try_exists().map_err(io)? {
        return Ok(Vec::new());
    }
    let rd = fs::read_dir(registry(repo)?).map_err(io)?;
    let mut out = Vec::new();
    for entry in rd {
        let p = entry.map_err(io)?.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        match load(&p) {
            Ok(parsed) => out.push(parsed),
            Err(e) if require_complete => return Err(e),
            Err(e) => eprintln!("Warning: skipping invalid worktree registry entry: {e}"),
        }
    }
    Ok(out)
}

fn live_worktrees(repo: &Repo) -> Result<Vec<PathBuf>> {
    let out = repo
        .git()
        .run_bytes(&["worktree", "list", "--porcelain", "-z"])?;
    let mut v = Vec::new();
    let mut path = None;
    for field in out.split(|b| *b == 0) {
        if let Some(raw) = field.strip_prefix(b"worktree ") {
            path = std::str::from_utf8(raw).ok();
        } else if field == b"detached"
            && let Some(p) = path.take()
            && let Ok(c) = fs::canonicalize(p)
        {
            v.push(c);
        }
    }
    Ok(v)
}

fn classify(repo: &Repo, entry: &Entry, live: &[PathBuf]) -> Result<Status> {
    let path = &entry.path;
    if path.as_os_str() != managed_path(entry).as_os_str() {
        return Ok(Status::Mismatched);
    }
    if !path
        .try_exists()
        .map_err(|e| Error::io("checking worktree path", e))?
    {
        return Ok(Status::Missing);
    }
    let canon = match fs::canonicalize(path) {
        Ok(c) => c,
        Err(_) => return Ok(Status::Mismatched),
    };
    if verify(repo, entry).is_err() {
        return Ok(Status::Mismatched);
    }
    Ok(if live.contains(&canon) {
        Status::Verified
    } else {
        Status::Mismatched
    })
}

/// Parses a plain integer (seconds) or a suffixed duration like `30s`,
/// `10m`, `2h`, `7d`.
pub fn parse_age(s: &str) -> Result<Duration> {
    let bad = || Error::Usage(format!("invalid duration '{s}'; use e.g. 30s, 10m, 2h, 7d"));
    let s = s.trim();
    if s.is_empty() {
        return Err(bad());
    }
    let (digits, unit) = match s.strip_suffix(['s', 'm', 'h', 'd']) {
        Some(d) => (d, s.as_bytes()[s.len() - 1] as char),
        None => (s, 's'),
    };
    let n: u64 = digits.parse().map_err(|_| bad())?;
    let secs = match unit {
        's' => n,
        'm' => n.saturating_mul(60),
        'h' => n.saturating_mul(3600),
        'd' => n.saturating_mul(86400),
        _ => unreachable!(),
    };
    Ok(Duration::from_secs(secs))
}

/// Previews (default) or removes (`apply`) worktrees that are registered,
/// finished, verifiably ours, and at least `min_age` old. Anything whose
/// ownership cannot be verified, or that is still active (including a
/// crashed run), is reported but never touched, with or without `apply`.
pub fn clean(repo: &Repo, min_age: Duration, apply: bool) -> Result<CleanReport> {
    let entries = load_all(repo, false)?;
    let live = live_worktrees(repo)?;
    let now = now_ms();
    let mut items = Vec::with_capacity(entries.len());
    for entry in entries {
        let age_secs = now.saturating_sub(entry.created_at_ms) / 1000;
        let status = classify(repo, &entry, &live)?;
        let eligible = status == Status::Verified
            && entry.state == State::Finished
            && age_secs >= min_age.as_secs();
        let mut item = CleanItem {
            run_id: entry.run_id.clone(),
            attempt: entry.attempt,
            path: entry.path.clone(),
            age_secs,
            state: entry.state,
            status,
            eligible,
            removed: false,
            error: None,
        };
        if apply && eligible {
            let registry_file = registry(repo)?.join(file_name(&entry.run_id, entry.attempt)?);
            if load(&registry_file)? != entry
                || classify(repo, &entry, &live_worktrees(repo)?)? != Status::Verified
            {
                return Err(invalid());
            }
            let path_str = entry.path.to_str().ok_or_else(|| {
                Error::Operational(format!(
                    "non-UTF-8 worktree path for {}/{}",
                    entry.run_id, entry.attempt
                ))
            });
            let removed = path_str
                .and_then(|p| {
                    failpoint("workspace-remove")?;
                    repo.git().run(&["worktree", "remove", "--force", "--", p])
                })
                .and_then(|_| fs::remove_file(&registry_file).map_err(io));
            match removed {
                Ok(()) => item.removed = true,
                Err(e) => item.error = Some(e.to_string()),
            }
        }
        items.push(item);
    }
    Ok(CleanReport {
        applied: apply,
        items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_clean_failure_reports_error_and_keeps_evidence() {
        let t = crate::race::common::TempRepo::new();
        t.write("a", "base");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let agents = ["mock:pass".to_string(), "mock:pass".to_string()];
        crate::race::execute(&repo, &agents, "", None, None, None, None).unwrap();
        arm_failpoint("workspace-remove");
        let report = clean(&repo, Duration::ZERO, true).unwrap();
        assert_eq!(report.items.len(), 2);
        let failed: Vec<_> = report.items.iter().filter(|i| i.error.is_some()).collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(report.items.iter().filter(|i| i.removed).count(), 1);
        let f = failed[0];
        assert!(!f.removed);
        assert!(f.path.exists());
        let reg = registry(&repo)
            .unwrap()
            .join(file_name(&f.run_id, f.attempt).unwrap());
        assert!(reg.exists());
        assert_eq!(
            crate::commands::clean_exit(
                report.applied,
                report
                    .items
                    .iter()
                    .map(|i| (i.error.is_some(), i.eligible, i.removed))
            ),
            1
        );
        let retry = clean(&repo, Duration::ZERO, true).unwrap();
        assert!(retry.items.iter().all(|i| i.removed && i.error.is_none()));
    }

    #[test]
    fn parses_plain_and_suffixed_durations() {
        assert_eq!(parse_age("30").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_age("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_age("10m").unwrap(), Duration::from_secs(600));
        assert_eq!(parse_age("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_age("7d").unwrap(), Duration::from_secs(604800));
        assert!(parse_age("").is_err());
        assert!(parse_age("abc").is_err());
        assert!(parse_age("-1").is_err());
    }
}
