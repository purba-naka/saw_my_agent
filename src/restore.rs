use std::collections::HashSet;
use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use serde::Serialize;

use crate::diff::{self, Change, Status};
use crate::error::{Error, Result};
use crate::snapshot::{self, Snapshot};
use crate::store::Repo;

mod planning;
mod recover;
mod select;
mod write;

use planning::action_for;
pub use planning::{plan, plan_paths};
pub use recover::recover;
pub use select::repo_paths;
use write::{delete_file, write_file};

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Create {
        path: String,
        mode: String,
        oid: String,
    },
    Overwrite {
        path: String,
        mode: String,
        oid: String,
    },
    Delete {
        path: String,
    },
    Skip {
        path: String,
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Plan {
    pub snapshot: String,
    pub target_tree: String,
    pub current_tree: String,
    /// Files and folders to restore, from the top of the repository; empty
    /// for all of them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    pub actions: Vec<Action>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Report {
    pub safety_snapshot: String,
    pub written: usize,
    pub deleted: usize,
    pub kept_new_files: Vec<String>,
    pub skipped: Vec<String>,
    /// True when the working tree, or the chosen part of it, now equals the
    /// snapshot exactly.
    pub verified: bool,
    /// Paths that differ from before though restore did not write them:
    /// something else did, or a restored `.gitignore` hides or shows them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub other_changes: Vec<String>,
}

/// Opens the repository root as a capability-safe directory handle. Every
/// operation performed through it (create, open, rename, remove, metadata)
/// resolves paths relative to this handle alone: even if a path component
/// is swapped for a symlink by something else while we are working, the
/// operation can never land outside `repo.root()`. A plain `Path` plus
/// `std::fs` cannot offer that guarantee, because the OS re-resolves the
/// whole path string fresh on every call, and whatever a prior check
/// observed can be gone by the time the real operation runs (see the
/// `toctou_race_*` regression test).
fn open_root(repo: &Repo) -> Result<Dir> {
    Dir::open_ambient_dir(repo.root(), ambient_authority())
        .map_err(|e| Error::io("opening repository root", e))
}

/// Whether an error says that nothing is at a path. A file where a parent
/// folder should be also means that; an access error does not.
pub(crate) fn is_absent(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// Applies a plan. Always takes a safety snapshot first. Files that were
/// created after the snapshot are removed only when `delete_new` is true.
pub fn apply(repo: &Repo, plan: &Plan, delete_new: bool) -> Result<Report> {
    let safety = snapshot::create(repo, Some("safety before restore"))?.snapshot;
    if safety.tree != plan.current_tree {
        return Err(Error::Operational(
            "Workspace changed; preview restore again".into(),
        ));
    }
    let target = snapshot::resolve(repo, &plan.snapshot)?;
    if plan_paths(repo, &target, &plan.paths)? != *plan {
        return Err(Error::Operational(
            "Restore plan changed; preview again".into(),
        ));
    }
    let changes = diff::diff_trees(repo.git(), &plan.current_tree, &plan.target_tree)?;
    // The journal names a file by its place among all changes, also when only
    // some are restored: `recover` works out the same list.
    let chosen: Vec<(usize, &Change)> = select::chosen(&changes, &plan.paths).collect();
    if !delete_new {
        select::check_kept(&chosen)?;
    }
    let dir = open_root(repo)?;
    let written_by = |action: &Action, ch: &Change| {
        !matches!(action, Action::Skip { .. }) && (delete_new || ch.status != Status::Deleted)
    };
    let pairs = plan.actions.iter().zip(&chosen);
    let touched = pairs.filter(|(action, (_, ch))| written_by(action, ch));
    let touched: Vec<&Change> = touched.map(|(_, (_, ch))| *ch).collect();
    preflight(repo, &dir, touched.iter().copied())?;
    let pending = repo.saw_dir().join("restore.pending");
    let mut marker = tempfile::NamedTempFile::new_in(repo.saw_dir()).map_err(journal_error)?;
    let header = Header {
        version: 1,
        root: repo.root().to_owned(),
        safety: safety.id.clone(),
        target: target.id,
        delete_new,
    };
    record(marker.as_file_mut(), &header)?;
    let mut journal = marker
        .persist_noclobber(&pending)
        .map_err(|e| journal_error(e.error))?;
    eprintln!("Recovery snapshot: {}", safety.id);
    let mut written = 0;
    let mut deleted = 0;
    let mut kept = Vec::new();
    let mut skipped = Vec::new();

    for (action, &(index, ch)) in plan.actions.iter().zip(&chosen) {
        let mutate = written_by(action, ch);
        if mutate {
            record(&mut journal, &Step { index, done: false })?;
        }
        match action {
            Action::Create { path, mode, oid } | Action::Overwrite { path, mode, oid } => {
                write_file(repo, &dir, path, mode, oid, ch)?;
                written += 1;
            }
            Action::Delete { path } => {
                if delete_new {
                    verify_source(repo, &dir, ch)?;
                    delete_file(&dir, path)?;
                    deleted += 1;
                } else {
                    kept.push(path.clone());
                }
            }
            Action::Skip { path, .. } => skipped.push(path.clone()),
        }
        if mutate {
            record(&mut journal, &Step { index, done: true })?;
        }
    }

    for ch in &touched {
        if !holds(repo, &dir, &ch.path, &ch.new_mode, &ch.new_oid)? {
            return Err(Error::Operational(
                "Restore verification failed; run doctor".into(),
            ));
        }
    }
    drop(journal);
    fs::remove_file(pending).map_err(|e| Error::io("clearing restore marker", e))?;

    // What was asked for is done and checked. The rest only informs, so it
    // cannot fail the restore: a restored `.gitignore` may show a nested
    // repository, of which no snapshot can be taken.
    let now = snapshot::capture_tree(repo).and_then(|now| {
        let seen = diff::diff_trees(repo.git(), &plan.current_tree, &now)?;
        Ok((now, seen))
    });
    let (now, seen) = match now {
        Ok((now, seen)) => (Some(now), seen),
        Err(e) => {
            eprintln!("Warning: restored, but the working tree cannot be compared afterwards: {e}");
            (None, Vec::new())
        }
    };
    let touched: HashSet<&str> = touched.iter().map(|ch| ch.path.as_str()).collect();
    let others = seen.into_iter().map(|ch| ch.path);
    let other_changes: Vec<String> = others.filter(|p| !touched.contains(p.as_str())).collect();
    // What could not be looked at is not verified.
    let compared = now.is_some();
    let verified = if plan.paths.is_empty() {
        now.is_some_and(|now| now == plan.target_tree)
    } else {
        let mut others = other_changes.iter();
        compared
            && kept.is_empty()
            && skipped.is_empty()
            && !others.any(|path| select::is_chosen(&plan.paths, path))
    };
    Ok(Report {
        safety_snapshot: safety.id,
        written,
        deleted,
        kept_new_files: kept,
        skipped,
        verified,
        other_changes,
    })
}

fn check_staging(repo: &Repo, rel: &str) -> Result<()> {
    #[cfg(unix)]
    let same = {
        use std::os::unix::fs::MetadataExt;
        let staging = fs::metadata(repo.saw_dir()).map_err(journal_error)?.dev();
        let dest = repo.root().join(rel);
        let mut same = false;
        for path in dest.ancestors() {
            match fs::symlink_metadata(path) {
                Ok(meta) => {
                    same = meta.dev() == staging;
                    break;
                }
                Err(e) if is_absent(&e) => continue,
                Err(e) => return Err(journal_error(e)),
            }
        }
        same
    };
    #[cfg(not(unix))]
    let same = fs::canonicalize(repo.saw_dir())
        .map_err(journal_error)?
        .components()
        .next()
        == fs::canonicalize(repo.root())
            .map_err(journal_error)?
            .components()
            .next();
    if !same {
        return Err(Error::Operational(format!(
            "Restore staging and {rel} must be on the same filesystem"
        )));
    }
    Ok(())
}

fn preflight<'a>(repo: &Repo, dir: &Dir, changes: impl Iterator<Item = &'a Change>) -> Result<()> {
    for ch in changes {
        verify_source(repo, dir, ch)?;
        if ch.status != Status::Deleted {
            check_staging(repo, &ch.path)?;
            if !repo.git().succeeds(&["cat-file", "-e", &ch.new_oid])? {
                return Err(Error::Operational("Missing restore object".into()));
            }
        }
    }
    Ok(())
}

#[derive(serde::Deserialize, Serialize)]
struct Header {
    version: u32,
    root: PathBuf,
    safety: String,
    target: String,
    delete_new: bool,
}
#[derive(serde::Deserialize, Serialize)]
struct Step {
    index: usize,
    done: bool,
}
fn journal_error(e: std::io::Error) -> Error {
    Error::io("Restore journal error; inspect doctor before continuing", e)
}
fn record(file: &mut fs::File, value: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(journal_error)
}

fn validate_path(p: &str) -> Result<()> {
    let path = Path::new(p);
    let ok = !p.is_empty()
        && path
            .components()
            .all(|c| matches!(c, Component::Normal(n) if !n.eq_ignore_ascii_case(".git")));
    if ok {
        Ok(())
    } else {
        Err(Error::UnsafePath(p.to_string()))
    }
}

/// Advisory early-rejection for unsupported path shapes (`.git`, traversal,
/// reserved Windows names, pre-existing symlinks along the way). This is a
/// fast, friendly error path, not the security boundary: the boundary is
/// `open_root`'s `Dir`, whose operations cannot escape `repo.root()` no
/// matter what changes on disk between this check and the actual write.
pub(crate) fn check_path(root: &Path, rel: &str) -> Result<()> {
    validate_path(rel)?;
    let mut path = root.to_owned();
    for part in rel.split('/') {
        if part.is_empty()
            || part == "."
            || part.contains(['\\', ':'])
            || part.ends_with([' ', '.'])
            || part.eq_ignore_ascii_case("git~1")
        {
            return Err(Error::UnsafePath(rel.into()));
        }
        path.push(part);
        match path.symlink_metadata() {
            Ok(meta) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if meta.file_attributes() & 0x400 != 0 {
                        return Err(Error::UnsafePath(rel.into()));
                    }
                }
                if meta.is_symlink() || !(meta.is_dir() || meta.is_file()) {
                    return Err(Error::UnsafePath(rel.into()));
                }
            }
            Err(e) if is_absent(&e) => {}
            Err(e) => return Err(Error::io("checking restore path", e)),
        }
    }
    Ok(())
}
fn matches_disk(repo: &Repo, dir: &Dir, path: &str, mode: &str, oid: &str) -> Result<bool> {
    check_path(repo.root(), path)?;
    let meta = match dir.symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if is_absent(&e) => return Ok(mode == "000000"),
        Err(e) => return Err(Error::io("checking restore file", e)),
    };
    if !meta.is_file() {
        return Ok(false);
    }
    #[cfg(unix)]
    let executable = {
        use cap_std::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = false;
    Ok(mode == if executable { "100755" } else { "100644" }
        && repo
            .git()
            .run(&["hash-object", "--no-filters", "--", path])?
            .trim()
            == oid)
}

/// Like `matches_disk`, for a finished write. A deleted file may have made
/// room for a folder.
fn holds(repo: &Repo, dir: &Dir, path: &str, mode: &str, oid: &str) -> Result<bool> {
    let folder = || dir.symlink_metadata(path).is_ok_and(|m| m.is_dir());
    Ok((mode == "000000" && folder()) || matches_disk(repo, dir, path, mode, oid)?)
}

fn verify_source(repo: &Repo, dir: &Dir, ch: &Change) -> Result<()> {
    let valid = matches_disk(repo, dir, &ch.path, &ch.old_mode, &ch.old_oid)?
        && (ch.status == Status::Added
            || !dir
                .metadata(&ch.path)
                .map_err(|e| Error::io("checking file permissions", e))?
                .permissions()
                .readonly());
    if !valid {
        return Err(Error::UnsafePath(ch.path.clone()));
    }
    Ok(())
}

// Test-only fault injection for the per-file write path. Armed with a
// stage name and the 1-based hit on which it fires; release builds compile
// `fail` to a no-op.
#[cfg(test)]
thread_local! {
    static FAILPOINT: std::cell::Cell<Option<(&'static str, u32)>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn fail(stage: &'static str) -> std::io::Result<()> {
    FAILPOINT.with(|f| match f.get() {
        Some((s, n)) if s == stage => {
            if n <= 1 {
                f.set(None);
                Err(std::io::Error::other(format!("failpoint {stage}")))
            } else {
                f.set(Some((s, n - 1)));
                Ok(())
            }
        }
        _ => Ok(()),
    })
}

#[cfg(not(test))]
#[inline(always)]
fn fail(_stage: &'static str) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests;
