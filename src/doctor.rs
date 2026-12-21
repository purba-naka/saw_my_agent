use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Serialize;

use crate::snapshot;
use crate::store::Repo;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Ok,
    Note,
    Warn,
    Fail,
}

#[derive(Debug, Serialize)]
pub struct Check {
    pub name: String,
    pub level: Level,
    pub detail: String,
}

fn check(name: &str, level: Level, detail: impl Into<String>) -> Check {
    Check {
        name: name.to_string(),
        level,
        detail: detail.into(),
    }
}

fn tool_version(program: &str) -> crate::Result<String> {
    use std::{io::Read, time::Duration};
    let mut child = crate::process::Managed::spawn(
        Command::new(program)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )?;
    let mut stdout = child.stdout()?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut prefix = Vec::new();
        let result = stdout
            .by_ref()
            .take(4096)
            .read_to_end(&mut prefix)
            .and_then(|_| std::io::copy(&mut stdout, &mut std::io::sink()));
        let _ = tx.send(result.map(|_| prefix));
    });
    let outcome = child.wait(Some(Duration::from_secs(10)))?;
    if outcome.code() != 0 {
        return Err(crate::Error::Operational(format!(
            "version probe exited with {}",
            outcome.code()
        )));
    }
    let bytes = rx
        .recv_timeout(Duration::from_secs(1))
        .map_err(|_| crate::Error::Operational("version probe output did not close".into()))?
        .map_err(|e| crate::Error::io("reading version probe", e))?;
    String::from_utf8_lossy(&bytes)
        .lines()
        .next()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .ok_or_else(|| crate::Error::Operational("empty version response".into()))
}

const TEMP_PREFIX: &str = "tmp-index-";

pub(crate) fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

/// Leftover temporary index from an interrupted snapshot. Only shapes this
/// tool creates are recognised; anything else is reported, never deleted.
enum Stale {
    /// Current layout: a real directory holding only `index` / `index.lock`.
    Dir(PathBuf, Vec<PathBuf>),
    /// Legacy layout: a plain file.
    File(PathBuf),
    Foreign(PathBuf),
}

fn classify(path: PathBuf) -> std::io::Result<Stale> {
    let meta = fs::symlink_metadata(&path)?;
    if is_link(&meta) {
        return Ok(Stale::Foreign(path));
    }
    if meta.is_file() {
        return Ok(Stale::File(path));
    }
    if !meta.is_dir() {
        return Ok(Stale::Foreign(path));
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(&path)? {
        let entry = entry?;
        let m = fs::symlink_metadata(entry.path())?;
        let known = matches!(entry.file_name().to_str(), Some("index" | "index.lock"));
        if !known || is_link(&m) || !m.is_file() {
            return Ok(Stale::Foreign(path));
        }
        files.push(entry.path());
    }
    Ok(Stale::Dir(path, files))
}

/// A missing state directory means nothing has been created yet.
fn stale_temp_indexes(saw_dir: &Path) -> std::io::Result<Vec<Stale>> {
    let rd = match fs::read_dir(saw_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for entry in rd {
        let entry = entry?;
        let named = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(TEMP_PREFIX));
        if named {
            out.push(classify(entry.path())?);
        }
    }
    Ok(out)
}

fn remove_stale(item: &Stale) -> std::io::Result<()> {
    match item {
        Stale::File(p) => fs::remove_file(p),
        Stale::Dir(p, files) => {
            for f in files {
                fs::remove_file(f)?;
            }
            // Non-recursive: fails if anything appeared since classification.
            fs::remove_dir(p)
        }
        Stale::Foreign(_) => Ok(()),
    }
}

fn temp_index_check(repo: &Repo, fix: bool, locked: bool) -> Check {
    let stale = match stale_temp_indexes(repo.saw_dir()) {
        Ok(s) => s,
        Err(e) => {
            return check(
                "temp indexes",
                Level::Warn,
                format!("cannot scan state directory: {e}"),
            );
        }
    };
    if stale.is_empty() {
        return check("temp indexes", Level::Ok, "none left over");
    }
    let foreign: Vec<String> = stale
        .iter()
        .filter_map(|s| match s {
            Stale::Foreign(p) => Some(p.display().to_string()),
            _ => None,
        })
        .collect();
    let owned = stale.len() - foreign.len();
    let mut notes = Vec::new();
    let mut level = Level::Warn;
    if fix && locked {
        let mut removed = 0;
        let mut failed = Vec::new();
        for s in stale.iter().filter(|s| !matches!(s, Stale::Foreign(_))) {
            match remove_stale(s) {
                Ok(()) => removed += 1,
                Err(e) => failed.push(e.to_string()),
            }
        }
        notes.push(format!("removed {removed} stale temporary index(es)"));
        if !failed.is_empty() {
            level = Level::Fail;
            notes.push(format!(
                "{} removal(s) failed: {}",
                failed.len(),
                failed.join("; ")
            ));
        } else if foreign.is_empty() {
            level = Level::Ok;
        }
    } else if owned > 0 {
        notes.push(format!(
            "{owned} stale temporary index(es); run doctor --fix"
        ));
    }
    if !foreign.is_empty() {
        notes.push(format!(
            "unrecognised entries left untouched: {}",
            foreign.join(", ")
        ));
    }
    check("temp indexes", level, notes.join("; "))
}

fn is_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Verifies with one bounded `cat-file --batch-check` that every snapshot
/// commit, its tree, and every run base still exist with the expected type.
fn integrity_checks(repo: &Repo) -> Vec<Check> {
    let mut out = Vec::new();
    let (snaps, unparsable) = match snapshot::list_checked(repo) {
        Ok(s) => s,
        Err(e) => return vec![check("snapshots", Level::Fail, e.to_string())],
    };
    let runs = match crate::race::list(repo) {
        Ok(r) => r,
        Err(e) => {
            out.push(check("runs", Level::Fail, e.to_string()));
            Vec::new()
        }
    };
    let mut wanted: Vec<(String, &'static str, String)> = Vec::new();
    let mut bad: Vec<String> = unparsable
        .iter()
        .map(|r| format!("snapshot ref {r} is unreadable"))
        .collect();
    for s in &snaps {
        if !is_oid(&s.id) || !is_oid(&s.tree) {
            bad.push(format!("snapshot {} has invalid object ids", s.id));
            continue;
        }
        wanted.push((s.id.clone(), "commit", format!("snapshot {}", s.id)));
        wanted.push((s.tree.clone(), "tree", format!("snapshot {} tree", s.id)));
    }
    let unreadable: Vec<&str> = runs
        .iter()
        .filter(|r| !r.readable)
        .map(|r| r.id.as_str())
        .collect();
    for r in runs.iter().filter(|r| r.readable) {
        wanted.push((r.base.clone(), "commit", format!("run {} base", r.id)));
    }
    if !wanted.is_empty() {
        let input: String = wanted
            .iter()
            .map(|(oid, _, _)| format!("{oid}\n"))
            .collect();
        match repo
            .git()
            .pipe(&["cat-file", "--batch-check"], &[], input.as_bytes())
        {
            Ok(reply) => {
                let lines: Vec<&str> = reply.lines().collect();
                for (i, (oid, kind, what)) in wanted.iter().enumerate() {
                    let ok = lines.get(i).is_some_and(|l| {
                        let mut f = l.split(' ');
                        f.next() == Some(oid.as_str()) && f.next() == Some(*kind)
                    });
                    if !ok {
                        bad.push(format!("{what}: {kind} {oid} missing or wrong type"));
                    }
                }
            }
            Err(e) => bad.push(format!("cannot verify objects: {e}")),
        }
    }
    let (snap_bad, run_bad): (Vec<String>, Vec<String>) =
        bad.into_iter().partition(|b| !b.starts_with("run "));
    out.push(if snap_bad.is_empty() {
        check(
            "snapshots",
            Level::Ok,
            format!("{} stored, objects verified", snaps.len()),
        )
    } else {
        check("snapshots", Level::Fail, snap_bad.join("; "))
    });
    if !unreadable.is_empty() || !run_bad.is_empty() {
        let mut d = run_bad;
        if !unreadable.is_empty() {
            d.push(format!(
                "unreadable run record(s): {}",
                unreadable.join(", ")
            ));
        }
        out.push(check("runs", Level::Warn, d.join("; ")));
    } else if !runs.is_empty() {
        out.push(check(
            "runs",
            Level::Ok,
            format!("{} recorded, bases verified", runs.len()),
        ));
    }
    out
}

pub fn run(start: &Path, fix: bool) -> Vec<Check> {
    let mut out = Vec::new();
    match tool_version("git") {
        Ok(v) => out.push(check("git", Level::Ok, v)),
        Err(e) => {
            out.push(check("git", Level::Fail, e.to_string()));
            return out;
        }
    }
    for tool in ["claude", "maki"] {
        match tool_version(tool) {
            Ok(v) => out.push(check(tool, Level::Ok, v)),
            Err(e) => out.push(check(
                tool,
                Level::Note,
                format!("optional probe unavailable: {e}"),
            )),
        }
    }

    let repo = match Repo::open(start) {
        Ok(r) => r,
        Err(e) => {
            // Contract: doctor fails cleanly (exit 2) outside a repository.
            out.push(check("repository", Level::Fail, e.to_string()));
            return out;
        }
    };
    out.push(check(
        "repository",
        Level::Ok,
        repo.root().display().to_string(),
    ));

    if let Ok(v) = repo.git().run(&["config", "--get", "core.autocrlf"]) {
        out.push(check(
            "core.autocrlf",
            Level::Note,
            format!("{} (snapshot capture bypasses Git filters)", v.trim()),
        ));
    }
    if cfg!(windows) {
        let on = repo
            .git()
            .run(&["config", "--get", "core.longpaths"])
            .map(|v| v.trim() == "true")
            .unwrap_or(false);
        if !on {
            out.push(check(
                "core.longpaths",
                Level::Warn,
                "not enabled; deep paths may fail in worktrees (git config core.longpaths true)",
            ));
        }
    }

    let lock = if repo.saw_dir().exists() || fix {
        Some(crate::lock::Lock::acquire(repo.saw_dir()))
    } else {
        None
    };
    if let Some(Err(e)) = &lock {
        out.push(check("lock", Level::Warn, e.to_string()));
    }
    if repo
        .saw_dir()
        .join("restore.pending")
        .try_exists()
        .unwrap_or(true)
    {
        out.push(check(
            "restore",
            Level::Warn,
            "Pending restore; inspect recover in the original worktree before continuing",
        ));
    }
    out.push(temp_index_check(&repo, fix, matches!(&lock, Some(Ok(_)))));
    out.extend(integrity_checks(&repo));
    if crate::workspace::has_interrupted(&repo) {
        out.push(check(
            "worktrees",
            Level::Warn,
            "A race worktree is active or the registry could not be verified. Inspect it before running `saw-my-agent clean`",
        ));
    } else {
        out.push(check("worktrees", Level::Ok, "no interrupted runs"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::race::common;

    fn repo() -> (common::TempRepo, Repo) {
        let t = common::TempRepo::new();
        t.write("a", "base");
        t.commit_all("base");
        let r = Repo::open(t.path()).unwrap();
        fs::create_dir_all(r.saw_dir()).unwrap();
        (t, r)
    }

    #[test]
    fn fix_removes_only_recognised_temp_indexes() {
        let (_t, r) = repo();
        let owned = r.saw_dir().join("tmp-index-abc123");
        fs::create_dir(&owned).unwrap();
        fs::write(owned.join("index"), "x").unwrap();
        fs::write(r.saw_dir().join("tmp-index-legacy"), "x").unwrap();
        let foreign = r.saw_dir().join("tmp-index-user");
        fs::create_dir(&foreign).unwrap();
        fs::write(foreign.join("notes.txt"), "keep").unwrap();

        let c = temp_index_check(&r, false, true);
        assert_eq!(c.level, Level::Warn);
        assert!(owned.exists());

        let c = temp_index_check(&r, true, true);
        assert_eq!(c.level, Level::Warn, "{}", c.detail);
        assert!(!owned.exists());
        assert!(!r.saw_dir().join("tmp-index-legacy").exists());
        assert_eq!(
            fs::read_to_string(foreign.join("notes.txt")).unwrap(),
            "keep"
        );
        assert!(c.detail.contains("untouched"));
    }

    #[test]
    fn fix_without_lock_deletes_nothing() {
        let (_t, r) = repo();
        let owned = r.saw_dir().join("tmp-index-abc123");
        fs::create_dir(&owned).unwrap();
        let c = temp_index_check(&r, true, false);
        assert_eq!(c.level, Level::Warn);
        assert!(owned.exists());
    }

    #[test]
    fn unreadable_state_dir_is_not_reported_clean() {
        if common::running_as_root() {
            eprintln!("skipping: running as root bypasses permissions");
            return;
        }
        let (_t, r) = repo();
        let owned = r.saw_dir().join("tmp-index-abc123");
        fs::create_dir(&owned).unwrap();
        let c = {
            let _deny = common::DenyGuard::new(r.saw_dir());
            temp_index_check(&r, true, true)
        };
        assert_eq!(c.level, Level::Warn, "{}", c.detail);
        assert!(c.detail.contains("cannot scan"), "{}", c.detail);
        assert!(owned.exists());
    }
    #[test]
    fn integrity_reports_missing_objects_and_corrupt_runs() {
        let (t, r) = repo();
        t.write("a", "unique snapshot content");
        let s = snapshot::create(&r, Some("ok")).unwrap().snapshot;
        let ok = integrity_checks(&r);
        assert!(ok.iter().all(|c| c.level == Level::Ok), "{ok:?}");

        let obj = t
            .path()
            .join(".git")
            .join("objects")
            .join(&s.tree[..2])
            .join(&s.tree[2..]);
        fs::remove_file(obj).unwrap();
        let checks = integrity_checks(&r);
        let snaps = checks.iter().find(|c| c.name == "snapshots").unwrap();
        assert_eq!(snaps.level, Level::Fail, "{}", snaps.detail);

        let run = r.saw_dir().join("runs").join("r123");
        fs::create_dir_all(&run).unwrap();
        fs::write(run.join("run.json"), "{broken").unwrap();
        let checks = integrity_checks(&r);
        let runs = checks.iter().find(|c| c.name == "runs").unwrap();
        assert_eq!(runs.level, Level::Warn);
        assert!(runs.detail.contains("r123"));
    }
}
