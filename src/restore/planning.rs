//! What a restore would do, without doing it.

use std::collections::{HashMap, HashSet};

use super::*;

/// Computes what restoring `target` would do. Touches nothing.
pub fn plan(repo: &Repo, target: &Snapshot) -> Result<Plan> {
    plan_paths(repo, target, &[])
}

/// Like `plan`, for some files and folders only. `paths` come from
/// `repo_paths`; one that has nothing to restore is an error, so that a typing
/// mistake is not taken for success.
pub fn plan_paths(repo: &Repo, target: &Snapshot, paths: &[String]) -> Result<Plan> {
    let current_tree = snapshot::capture_tree(repo)?;
    let changes = diff::diff_trees(repo.git(), &current_tree, &target.tree)?;
    select::check(&changes, paths)?;
    let dir = open_root(repo)?;
    let deleted = changes.iter().filter(|ch| ch.status == Status::Deleted);
    let deleted: HashSet<&str> = deleted.map(|ch| ch.path.as_str()).collect();
    let spellings = Spellings::new(repo.root(), &changes);
    let mut actions = Vec::new();
    for (_, ch) in select::chosen(&changes, paths) {
        validate_path(&ch.path)?;
        if snapshot::sensitive(&ch.path) {
            return Err(Error::UnsafePath(ch.path.clone()));
        }
        actions.push(match spellings.same_file(ch) {
            Some(other) => skip(
                &ch.path,
                format!("on this disk the same file as {other}; use git mv to choose one name"),
            ),
            None => match file_above(&dir, &ch.path, |path| deleted.contains(path)) {
                Some(folder) if ch.status == Status::Added => skip(
                    &ch.path,
                    format!(
                        "a file is in place of the folder {folder}; restore again once it is gone"
                    ),
                ),
                _ => action_for(&dir, ch)?,
            },
        });
    }
    Ok(Plan {
        snapshot: target.id.clone(),
        target_tree: target.tree.clone(),
        current_tree,
        paths: paths.to_vec(),
        actions,
    })
}

fn skip(path: &str, reason: String) -> Action {
    Action::Skip {
        path: path.to_owned(),
        reason,
    }
}

/// `Foo.js` that became `foo.js` looks like one file gone and one new, but is
/// a single file where the disk ignores case. Deleting the new one would lose
/// both.
struct Spellings<'a> {
    root: &'a Path,
    by_lower_case: HashMap<String, Vec<&'a Change>>,
    /// `.git` is there under another spelling too.
    disk_ignores_case: bool,
}

impl<'a> Spellings<'a> {
    fn new(root: &'a Path, changes: &'a [Change]) -> Spellings<'a> {
        let mut by_lower_case: HashMap<String, Vec<&Change>> = HashMap::new();
        for ch in changes {
            let same = by_lower_case.entry(ch.path.to_lowercase());
            same.or_default().push(ch);
        }
        Spellings {
            root,
            by_lower_case,
            disk_ignores_case: root.join(".GIT").exists(),
        }
    }

    /// Another changed path that is, or would become, the same file on disk.
    fn same_file(&self, ch: &Change) -> Option<&'a str> {
        let similar = self.by_lower_case.get(&ch.path.to_lowercase())?;
        let real = |path: &str| fs::canonicalize(self.root.join(path)).ok();
        let same = similar.iter().find(|other| {
            if other.path == ch.path {
                return false;
            }
            // Two files to create: the first one gets the place.
            let both_new = (ch.status, other.status) == (Status::Added, Status::Added);
            (both_new && self.disk_ignores_case && other.path < ch.path)
                || real(&ch.path).is_some_and(|place| Some(place) == real(&other.path))
        });
        same.map(|other| other.path.as_str())
    }
}

/// A folder of `path` that is a file on disk, unless that file is `leaving`.
pub(super) fn file_above<'a>(
    dir: &Dir,
    path: &'a str,
    leaving: impl Fn(&str) -> bool,
) -> Option<&'a str> {
    let mut folders = path.match_indices('/').map(|(at, _)| &path[..at]);
    folders
        .find(|folder| !leaving(folder) && dir.symlink_metadata(folder).is_ok_and(|m| m.is_file()))
}

/// Whether anything (file, dir, link) occupies `rel`. Errors other than
/// absence must not be read as "free to create".
pub(super) fn occupied(dir: &Dir, rel: &str) -> Result<bool> {
    match dir.symlink_metadata(rel) {
        Ok(_) => Ok(true),
        Err(e) if is_absent(&e) => Ok(false),
        Err(e) => Err(Error::io("checking restore target", e)),
    }
}

pub(super) fn action_for(dir: &Dir, ch: &Change) -> Result<Action> {
    let path = ch.path.clone();
    let special = matches!(ch.new_mode.as_str(), "120000" | "160000");
    Ok(match ch.status {
        Status::Deleted => Action::Delete { path },
        _ if special => Action::Skip {
            path,
            reason: "symlink or submodule entries are not restored".into(),
        },
        Status::Added => {
            if dir.symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                Action::Skip {
                    path,
                    reason: "a folder is in its place; restore again once it is gone".into(),
                }
            } else if occupied(dir, &ch.path)? {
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
