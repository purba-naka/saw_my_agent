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

mod recover;
mod write;

pub use recover::recover;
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
    pub actions: Vec<Action>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Report {
    pub safety_snapshot: String,
    pub written: usize,
    pub deleted: usize,
    pub kept_new_files: Vec<String>,
    pub skipped: Vec<String>,
    /// True when the working tree now equals the snapshot exactly.
    pub verified: bool,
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

/// Computes what restoring `target` would do. Touches nothing.
pub fn plan(repo: &Repo, target: &Snapshot) -> Result<Plan> {
    let current_tree = snapshot::capture_tree(repo)?;
    let changes = diff::diff_trees(repo.git(), &current_tree, &target.tree)?;
    let dir = open_root(repo)?;
    let mut actions = Vec::with_capacity(changes.len());
    for ch in &changes {
        validate_path(&ch.path)?;
        if snapshot::sensitive(&ch.path) {
            return Err(Error::UnsafePath(ch.path.clone()));
        }
        actions.push(action_for(&dir, ch)?);
    }
    Ok(Plan {
        snapshot: target.id.clone(),
        target_tree: target.tree.clone(),
        current_tree,
        actions,
    })
}

/// Whether anything (file, dir, link) occupies `rel`. Only NotFound means
/// absent; other errors (e.g. access denied) must not be read as "free to create".
fn occupied(dir: &Dir, rel: &str) -> Result<bool> {
    match dir.symlink_metadata(rel) {
        Ok(_) => Ok(true),
        // A file where a parent directory should be (restore deletes it before
        // creating the child) also means the target itself does not exist.
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(Error::io("checking restore target", e)),
    }
}

fn action_for(dir: &Dir, ch: &Change) -> Result<Action> {
    let path = ch.path.clone();
    let special = matches!(ch.new_mode.as_str(), "120000" | "160000");
    Ok(match ch.status {
        Status::Deleted => Action::Delete { path },
        _ if special => Action::Skip {
            path,
            reason: "symlink or submodule entries are not restored".into(),
        },
        Status::Added => {
            if occupied(dir, &ch.path)? {
                Action::Skip {
                    path,
                    reason: "exists on disk but is ignored by git; not overwritten".into(),
                }
            } else {
                Action::Create {
                    path,
                    mode: ch.new_mode.clone(),
                    oid: ch.new_oid.clone(),
                }
            }
        }
        Status::Modified | Status::TypeChanged => Action::Overwrite {
            path,
            mode: ch.new_mode.clone(),
            oid: ch.new_oid.clone(),
        },
    })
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
    if self::plan(repo, &target)? != *plan {
        return Err(Error::Operational(
            "Restore plan changed; preview again".into(),
        ));
    }
    let changes = diff::diff_trees(repo.git(), &plan.current_tree, &plan.target_tree)?;
    let dir = open_root(repo)?;
    preflight(repo, &dir, plan, &changes, delete_new)?;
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

    for (index, (action, ch)) in plan.actions.iter().zip(&changes).enumerate() {
        let mutate =
            !matches!(action, Action::Skip { .. }) && (delete_new || ch.status != Status::Deleted);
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

    let now = snapshot::capture_tree(repo)?;
    let remaining = diff::diff_trees(repo.git(), &now, &plan.target_tree)?;
    if remaining
        .iter()
        .any(|ch| !kept.contains(&ch.path) && !skipped.contains(&ch.path))
    {
        return Err(Error::Operational(
            "Restore verification failed; run doctor".into(),
        ));
    }
    drop(journal);
    fs::remove_file(pending).map_err(|e| Error::io("clearing restore marker", e))?;
    Ok(Report {
        safety_snapshot: safety.id,
        written,
        deleted,
        kept_new_files: kept,
        skipped,
        verified: now == plan.target_tree,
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
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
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

fn preflight(
    repo: &Repo,
    dir: &Dir,
    plan: &Plan,
    changes: &[Change],
    delete_new: bool,
) -> Result<()> {
    for (action, ch) in plan.actions.iter().zip(changes) {
        if matches!(action, Action::Skip { .. }) || (!delete_new && ch.status == Status::Deleted) {
            continue;
        }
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
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io("checking restore path", e)),
        }
    }
    Ok(())
}
fn matches_disk(repo: &Repo, dir: &Dir, path: &str, mode: &str, oid: &str) -> Result<bool> {
    check_path(repo.root(), path)?;
    let meta = match dir.symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(mode == "000000"),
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
