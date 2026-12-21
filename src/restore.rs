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
pub fn recover(repo: &Repo, apply: bool) -> Result<Plan> {
    let pending = repo.saw_dir().join("restore.pending");
    let data = fs::read(&pending).map_err(journal_error)?;
    let invalid =
        || Error::Operational("Invalid or legacy restore journal; manual review required".into());
    let mut lines = data.split_inclusive(|c| *c == b'\n');
    let header: Header =
        serde_json::from_slice(lines.next().ok_or_else(invalid)?).map_err(|_| invalid())?;
    if header.version != 1 || header.root != repo.root() {
        return Err(invalid());
    }
    let safety = snapshot::resolve(repo, &header.safety)?;
    let target = snapshot::resolve(repo, &header.target)?;
    if safety.id != header.safety || target.id != header.target {
        return Err(invalid());
    }
    let original = diff::diff_trees(repo.git(), &safety.tree, &target.tree)?;
    let mut started = std::collections::BTreeSet::new();
    let mut active = None;
    let mut last = None;
    for line in lines {
        if !line.ends_with(b"\n") {
            break;
        }
        let step: Step = serde_json::from_slice(line).map_err(|_| invalid())?;
        let ch = original.get(step.index).ok_or_else(invalid)?;
        if step.done {
            if active.take() != Some(step.index) {
                return Err(invalid());
            }
        } else {
            if active.is_some()
                || last.is_some_and(|i| i >= step.index)
                || (!header.delete_new && ch.status == Status::Deleted)
            {
                return Err(invalid());
            }
            started.insert(&ch.path);
            active = Some(step.index);
            last = active;
        }
    }
    let mut rollback = plan(repo, &safety)?;
    let dir = open_root(repo)?;
    let conflict = |path: &str| {
        Error::Operational(format!(
            "Recovery conflict: {path}; preserve edits and review manually"
        ))
    };
    for ch in diff::diff_trees(repo.git(), &rollback.current_tree, &safety.tree)? {
        if !started.contains(&ch.path)
            && (ch.status != Status::Added
                || !matches_disk(repo, &dir, &ch.path, &ch.new_mode, &ch.new_oid)?)
        {
            return Err(conflict(&ch.path));
        }
    }
    rollback.actions.clear();
    let mut changes = Vec::new();
    for ch in diff::diff_trees(repo.git(), &target.tree, &safety.tree)? {
        if !started.contains(&ch.path) {
            continue;
        }
        if snapshot::sensitive(&ch.path) {
            return Err(Error::UnsafePath(ch.path));
        }
        if matches_disk(repo, &dir, &ch.path, &ch.new_mode, &ch.new_oid)? {
            continue;
        }
        let action = action_for(&dir, &ch)?;
        if matches!(action, Action::Skip { .. })
            || !matches_disk(repo, &dir, &ch.path, &ch.old_mode, &ch.old_oid)?
        {
            return Err(conflict(&ch.path));
        }
        rollback.actions.push(action);
        changes.push(ch);
    }

    preflight(repo, &dir, &rollback, &changes, true)?;
    if apply {
        let backup = snapshot::create(repo, Some("safety before recovery"))?.snapshot;
        if backup.tree != rollback.current_tree {
            return Err(Error::Operational(
                "Workspace changed during recovery".into(),
            ));
        }
        eprintln!("Pre-recovery snapshot: {}", backup.id);
        for ch in changes {
            if ch.status == Status::Deleted {
                verify_source(repo, &dir, &ch)?;
                delete_file(&dir, &ch.path)?
            } else {
                write_file(repo, &dir, &ch.path, &ch.new_mode, &ch.new_oid, &ch)?
            }
        }
        if snapshot::capture_tree(repo)? != safety.tree {
            return Err(Error::Operational(
                "Recovery incomplete; journal retained".into(),
            ));
        }
        fs::remove_file(pending).map_err(journal_error)?;
    }
    Ok(rollback)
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

fn write_file(repo: &Repo, dir: &Dir, rel: &str, mode: &str, oid: &str, ch: &Change) -> Result<()> {
    let content = repo.git().run_bytes(&["cat-file", "blob", oid])?;
    verify_source(repo, dir, ch)?;
    let rel_path = Path::new(rel);
    if let Some(parent) = rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        dir.create_dir_all(parent)
            .map_err(|e| Error::io(format!("creating directory for {rel}"), e))?;
    }
    let staging =
        Dir::open_ambient_dir(repo.saw_dir(), ambient_authority()).map_err(journal_error)?;
    let mut file = tempfile::NamedTempFile::new_in(repo.saw_dir())
        .map_err(|e| Error::io("creating restore temporary file", e))?;
    file.write_all(&content)
        .and_then(|_| fail("write"))
        .and_then(|_| file.as_file().sync_all())
        .and_then(|_| fail("sync"))
        .map_err(|e| Error::io("writing restore file", e))?;
    #[cfg(unix)]
    {
        use cap_std::fs::PermissionsExt;
        use std::os::unix::fs::PermissionsExt as _;
        let previous = if ch.status == Status::Added {
            0o600
        } else {
            dir.metadata(rel)
                .map_err(|e| Error::io("reading permissions", e))?
                .permissions()
                .mode()
                & 0o777
        };
        let perm = if mode == "100755" {
            previous | 0o100
        } else {
            previous & !0o111
        };
        fail("chmod")
            .and_then(|_| {
                file.as_file()
                    .set_permissions(fs::Permissions::from_mode(perm))
            })
            .map_err(|e| Error::io("setting permissions", e))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    let tmp = file.into_temp_path();
    let name = tmp
        .file_name()
        .ok_or_else(|| Error::UnsafePath(rel.into()))?;
    fail("verify2").map_err(|e| Error::io("verifying restore source", e))?;
    verify_source(repo, dir, ch)?;
    fail("link")
        .and_then(|_| {
            if ch.status == Status::Added {
                staging.hard_link(name, dir, rel)
            } else {
                staging.rename(name, dir, rel)
            }
        })
        .map_err(|e| Error::io(format!("restoring {rel}"), e))?;
    Ok(())
}

fn delete_file(dir: &Dir, rel: &str) -> Result<()> {
    match dir.remove_file(rel) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io(format!("deleting {rel}"), e)),
    }
    let mut parent = Path::new(rel).parent();
    while let Some(d) = parent.filter(|p| !p.as_os_str().is_empty()) {
        if dir.remove_dir(d).is_err() {
            break;
        }
        parent = d.parent();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_paths() {
        assert!(validate_path("src/a.rs").is_ok());
        assert!(validate_path("../x").is_err());
        assert!(validate_path("a/../../x").is_err());
        assert!(validate_path(".git/config").is_err());
        assert!(validate_path(".GIT/config").is_err());
        assert!(validate_path("").is_err());
        #[cfg(unix)]
        assert!(validate_path("/etc/passwd").is_err());
    }

    #[test]
    fn occupied_distinguishes_absent_from_present() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("here.txt"), b"x").unwrap();
        std::fs::create_dir(tmp.path().join("sub")).unwrap();
        let dir = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
        assert!(occupied(&dir, "here.txt").unwrap());
        assert!(occupied(&dir, "sub").unwrap());
        assert!(!occupied(&dir, "missing.txt").unwrap());
        assert!(!occupied(&dir, "sub/missing.txt").unwrap());
        assert!(!occupied(&dir, "here.txt/child").unwrap());
    }

    fn stray_temps(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_owned()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let e = e.unwrap();
                let name = e.file_name().to_string_lossy().into_owned();
                if name == ".git" && d != dir {
                    continue;
                }
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else if name.starts_with(".tmp") {
                    out.push(e.path());
                }
            }
        }
        out
    }

    /// Fails `stage` on its `hit`-th occurrence during apply and proves the
    /// journal lets `recover` roll back, after which a fresh restore succeeds.
    fn fail_midway(stage: &'static str, hit: u32) {
        let t = crate::race::common::TempRepo::new();
        for f in ["a.txt", "b.txt", "c.txt", "keep.txt"] {
            t.write(f, format!("committed {f}"));
        }
        t.commit_all("base");
        let target_files = [
            ("a.txt", "target a"),
            ("b.txt", "target b"),
            ("c.txt", "target c"),
            ("d.txt", "target d"),
        ];
        for (f, c) in target_files {
            t.write(f, c);
        }
        let repo = Repo::open(t.path()).unwrap();
        let target = snapshot::create(&repo, Some("target")).unwrap().snapshot;
        for f in ["a.txt", "b.txt", "c.txt"] {
            t.write(f, format!("current {f}"));
        }
        std::fs::remove_file(t.file("d.txt")).unwrap();
        let current: Vec<(String, Vec<u8>)> = ["a.txt", "b.txt", "c.txt"]
            .iter()
            .map(|f| (f.to_string(), t.read(f)))
            .collect();
        let head = t.git(&["rev-parse", "HEAD"]);
        let index = t.git(&["ls-files", "-s"]);
        let state = t.user_state();

        let p = plan(&repo, &target).unwrap();
        FAILPOINT.with(|f| f.set(Some((stage, hit))));
        let err = apply(&repo, &p, true);
        let armed = FAILPOINT.with(|f| f.replace(None));
        assert!(err.is_err(), "{stage}: apply should fail");
        assert!(armed.is_none(), "{stage}: failpoint never fired");
        assert!(
            stray_temps(repo.saw_dir()).is_empty(),
            "{stage}: temp in saw"
        );
        assert!(stray_temps(t.path()).is_empty(), "{stage}: temp in tree");
        let pending = repo.saw_dir().join("restore.pending");
        assert!(pending.exists(), "{stage}: journal missing");
        assert_eq!(t.read("keep.txt"), b"committed keep.txt");

        recover(&repo, true).unwrap();
        assert!(!pending.exists(), "{stage}: journal retained");
        for (f, c) in &current {
            assert_eq!(&t.read(f), c, "{stage}: {f} not rolled back");
        }
        assert!(!t.exists("d.txt"), "{stage}: d.txt not rolled back");

        let p = plan(&repo, &target).unwrap();
        apply(&repo, &p, true).unwrap();
        assert!(!pending.exists());
        for (f, c) in target_files {
            assert_eq!(t.read(f), c.as_bytes(), "{stage}: {f} not restored");
        }
        assert_eq!(t.read("keep.txt"), b"committed keep.txt");
        assert!(stray_temps(repo.saw_dir()).is_empty());
        assert!(stray_temps(t.path()).is_empty());
        assert_eq!(t.git(&["rev-parse", "HEAD"]), head);
        assert_eq!(t.git(&["ls-files", "-s"]), index);
        // Worktree content differs now; refs, stash and index must not.
        assert_eq!(t.user_state()[1..], state[1..]);
    }

    #[test]
    fn recovers_after_write_failure() {
        fail_midway("write", 2);
    }

    #[test]
    fn recovers_after_sync_failure() {
        fail_midway("sync", 2);
    }

    #[cfg(unix)]
    #[test]
    fn recovers_after_chmod_failure() {
        fail_midway("chmod", 2);
    }

    #[test]
    fn recovers_after_second_verify_failure() {
        fail_midway("verify2", 2);
    }

    #[test]
    fn recovers_after_rename_failure() {
        fail_midway("link", 2);
    }

    #[test]
    fn recovers_after_hard_link_failure() {
        // Fourth write is d.txt, the only Added file, so it uses hard_link.
        fail_midway("link", 4);
    }
}
