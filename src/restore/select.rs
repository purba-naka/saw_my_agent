//! Restoring only some files and folders.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use crate::diff::{Change, Status};
use crate::error::{Error, Result};
use crate::snapshot;

/// Stands for the whole repository.
const TOP: &str = ".";

/// Turns paths as typed in the folder `start` into paths from the top of the
/// repository at `root`. The files need not exist: restoring a deleted one is
/// the point.
pub fn repo_paths(root: &Path, start: &Path, given: &[PathBuf]) -> Result<Vec<String>> {
    if given.is_empty() {
        return Ok(Vec::new());
    }
    let real = |path: &Path| {
        std::fs::canonicalize(path).map_err(|e| Error::io("resolving the current folder", e))
    };
    let (real_root, real_start) = (real(root)?, real(start)?);
    let mut paths = Vec::new();
    for path in given {
        let path = from_top(root, &real_root, &real_start, path)?;
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn from_top(root: &Path, real_root: &Path, real_start: &Path, given: &Path) -> Result<String> {
    let refuse = |why: &str| Error::Usage(format!("cannot restore {}: {why}", given.display()));
    let outside = || refuse("it is outside the repository");
    if given.as_os_str().is_empty() {
        return Err(refuse("the path is empty"));
    }
    let mut parts: Vec<&str> = Vec::new();
    let resolved;
    let rest = if given.is_absolute() {
        resolved = below_root(root, real_root, given).ok_or_else(outside)?;
        &resolved
    } else {
        let folder = real_start.strip_prefix(real_root).map_err(|_| outside())?;
        for part in folder.components() {
            parts.push(
                part.as_os_str()
                    .to_str()
                    .ok_or_else(|| refuse("it is not valid Unicode"))?,
            );
        }
        given
    };
    for part in rest.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop().ok_or_else(outside)?;
            }
            Component::Normal(name) => {
                parts.push(
                    name.to_str()
                        .ok_or_else(|| refuse("it is not valid Unicode"))?,
                );
            }
            Component::Prefix(_) | Component::RootDir => return Err(outside()),
        }
    }
    if parts.iter().any(|p| p.eq_ignore_ascii_case(".git")) {
        return Err(refuse("Git's own files are never restored"));
    }
    match parts.is_empty() {
        true => Ok(TOP.to_owned()),
        false => Ok(parts.join("/")),
    }
}

/// An absolute path from the top of the repository. The same place can be
/// written in several ways (short names, another case, a link), so the folder
/// it is in is looked up when the text alone does not match.
fn below_root(root: &Path, real_root: &Path, given: &Path) -> Option<PathBuf> {
    let direct = given.strip_prefix(root);
    if let Ok(rest) = direct.or_else(|_| given.strip_prefix(real_root)) {
        return Some(rest.to_owned());
    }
    if std::fs::canonicalize(given).is_ok_and(|real| real == real_root) {
        return Some(PathBuf::new());
    }
    given.ancestors().skip(1).find_map(|folder| {
        let real = std::fs::canonicalize(folder).ok()?;
        let rest = given.strip_prefix(folder).ok()?;
        // Behind a link, `..` would not lead where the text says.
        if rest.components().any(|c| c == Component::ParentDir) {
            return None;
        }
        Some(real.strip_prefix(real_root).ok()?.join(rest))
    })
}

fn covers(chosen: &str, path: &str) -> bool {
    let rest = path.strip_prefix(chosen);
    chosen == TOP || rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub(super) fn is_chosen(paths: &[String], path: &str) -> bool {
    paths.is_empty() || paths.iter().any(|p| covers(p, path))
}

/// The chosen changes, each with its place among all of them.
pub(super) fn chosen<'a>(
    changes: &'a [Change],
    paths: &'a [String],
) -> impl Iterator<Item = (usize, &'a Change)> {
    let all = changes.iter().enumerate();
    all.filter(|(_, ch)| is_chosen(paths, &ch.path))
}

/// Refuses a selection that cannot be carried out as a whole.
pub(super) fn check(changes: &[Change], paths: &[String]) -> Result<()> {
    for path in paths {
        if changes.iter().any(|ch| covers(path, &ch.path)) {
            continue;
        }
        return Err(Error::Usage(if snapshot::sensitive(path) {
            format!("cannot restore {path}: files that may hold secrets are never in a snapshot")
        } else {
            format!(
                "nothing to restore for {path}: it is the same as in the snapshot, ignored by Git, or misspelled"
            )
        }));
    }
    if paths.is_empty() {
        return Ok(());
    }
    let others = changes.iter().filter(|ch| !is_chosen(paths, &ch.path));
    match in_the_way(others, chosen(changes, paths).map(|(_, ch)| ch)) {
        Some((path, file)) => Err(Error::Usage(format!(
            "cannot restore {path}: {file} is a file now and was a folder; choose {file} instead"
        ))),
        None => Ok(()),
    }
}

/// Refuses a restore that would keep a new file where a folder has to be.
pub(super) fn check_kept(chosen: &[(usize, &Change)]) -> Result<()> {
    let all = || chosen.iter().map(|(_, ch)| *ch);
    match in_the_way(all(), all()) {
        Some((path, file)) => Err(Error::Usage(format!(
            "cannot restore {path}: the new file {file} is in its place; use --delete-new"
        ))),
        None => Ok(()),
    }
}

/// The first of `wanted` that needs a folder where `kept` has a file which is
/// not in the snapshot, and that file.
fn in_the_way<'a>(
    kept: impl Iterator<Item = &'a Change>,
    wanted: impl Iterator<Item = &'a Change>,
) -> Option<(&'a str, &'a str)> {
    let new = kept.filter(|ch| ch.status == Status::Deleted);
    let new: HashSet<&str> = new.map(|ch| ch.path.as_str()).collect();
    let mut wanted = wanted.filter(|ch| ch.status != Status::Deleted);
    wanted.find_map(|ch| {
        let mut folders = ch.path.match_indices('/').map(|(at, _)| &ch.path[..at]);
        let file = folders.find(|folder| new.contains(folder))?;
        Some((ch.path.as_str(), file))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_start_at_the_folder_they_are_typed_in() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sub = root.join("web/src");
        std::fs::create_dir_all(&sub).unwrap();
        let from = |start: &Path, path: &str| repo_paths(root, start, &[path.into()]);
        for (start, path, expected) in [
            (root, "a.js", "a.js"),
            (root, "./web//src/", "web/src"),
            (root, "web/../gone/b.js", "gone/b.js"),
            (root, ".", "."),
            (&sub, "a.js", "web/src/a.js"),
            (&sub, "../../a.js", "a.js"),
            (&sub, "../..", "."),
        ] {
            assert_eq!(from(start, path).unwrap(), [expected], "{path}");
        }
        let absolute = root.join("web").join("gone.js");
        assert_eq!(
            repo_paths(root, &sub, &[absolute, "../gone.js".into()]).unwrap(),
            ["web/gone.js"]
        );
        for path in ["../x", "", ".git/config", "web/.GIT", "a/../../x"] {
            assert!(matches!(from(root, path), Err(Error::Usage(_))), "{path:?}");
        }
        let elsewhere = tempfile::tempdir().unwrap();
        let other = elsewhere.path().join("x");
        assert!(repo_paths(root, root, &[other]).is_err());
    }

    #[test]
    fn a_folder_covers_what_is_below_it_and_nothing_else() {
        let paths = ["src/a".to_owned()];
        assert!(is_chosen(&paths, "src/a"));
        assert!(is_chosen(&paths, "src/a/b.js"));
        assert!(!is_chosen(&paths, "src/ab.js"));
        assert!(!is_chosen(&paths, "src"));
        assert!(is_chosen(&[], "anything"));
        assert!(is_chosen(&[TOP.to_owned()], "anything"));
    }
}
