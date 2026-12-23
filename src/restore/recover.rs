use std::collections::BTreeSet;

use super::planning::file_above;
use super::*;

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
    let mut started = BTreeSet::new();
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
    let dir = open_root(repo)?;
    let conflict = |path: &str| {
        Error::Operational(format!(
            "Recovery conflict: {path}; preserve edits and review manually"
        ))
    };
    // A restored `.gitignore` may show files that were there all along. They
    // are not touched, and are hidden again once it is rolled back.
    let rules: Vec<&String> = started
        .iter()
        .copied()
        .filter(|path| *path == ".gitignore" || path.ends_with("/.gitignore"))
        .collect();
    let rules_changed = !rules.is_empty();
    let mut rollback = match plan(repo, &safety) {
        Err(e) if rules_changed && !apply => {
            return Err(Error::Operational(format!(
                "no preview: a restored .gitignore shows something no snapshot can hold ({e}). \
                 recover --apply puts back the earlier .gitignore first, then the rest"
            )));
        }
        Err(_) if rules_changed => {
            // What it replaces is the content of a snapshot, so nothing is lost.
            for ch in diff::diff_trees(repo.git(), &target.tree, &safety.tree)? {
                if !rules.contains(&&ch.path)
                    || holds(repo, &dir, &ch.path, &ch.new_mode, &ch.new_oid)?
                {
                    continue;
                }
                if !matches_disk(repo, &dir, &ch.path, &ch.old_mode, &ch.old_oid)? {
                    return Err(conflict(&ch.path));
                }
                put_back(repo, &dir, &ch)?;
            }
            plan(repo, &safety)?
        }
        planned => planned?,
    };
    for ch in diff::diff_trees(repo.git(), &rollback.current_tree, &safety.tree)? {
        if rules_changed && ch.status == Status::Deleted {
            continue;
        }
        if !started.contains(&ch.path)
            && (ch.status != Status::Added
                || !matches_disk(repo, &dir, &ch.path, &ch.new_mode, &ch.new_oid)?)
        {
            return Err(conflict(&ch.path));
        }
    }
    // Deletions come first: a file may have to return where the interrupted
    // restore made a folder.
    let (mut changes, mut writes) = (Vec::new(), Vec::new());
    for ch in diff::diff_trees(repo.git(), &target.tree, &safety.tree)? {
        if !started.contains(&ch.path) {
            continue;
        }
        if snapshot::sensitive(&ch.path) {
            return Err(Error::UnsafePath(ch.path));
        }
        if holds(repo, &dir, &ch.path, &ch.new_mode, &ch.new_oid)? {
            continue;
        }
        if ch.status != Status::Deleted {
            writes.push(ch);
        } else if matches_disk(repo, &dir, &ch.path, &ch.old_mode, &ch.old_oid)? {
            changes.push(ch);
        } else {
            return Err(conflict(&ch.path));
        }
    }
    let leaving: HashSet<String> = changes.iter().map(|ch| ch.path.clone()).collect();
    let (folders, writes): (Vec<_>, Vec<_>) = writes
        .into_iter()
        .partition(|ch| dir.symlink_metadata(&ch.path).is_ok_and(|m| m.is_dir()));
    for ch in &folders {
        if ch.status != Status::Added || !holds_only(&dir, &ch.path, &leaving, &started)? {
            return Err(conflict(&ch.path));
        }
    }
    for ch in &writes {
        if let Some(file) = file_above(&dir, &ch.path, |path| leaving.contains(path)) {
            return Err(conflict(file));
        }
        if !matches_disk(repo, &dir, &ch.path, &ch.old_mode, &ch.old_oid)? {
            return Err(conflict(&ch.path));
        }
    }
    changes.extend(writes);
    preflight(repo, &dir, changes.iter())?;

    rollback.actions.clear();
    for ch in &changes {
        let action = action_for(&dir, ch)?;
        if matches!(action, Action::Skip { .. }) {
            return Err(conflict(&ch.path));
        }
        rollback.actions.push(action);
    }
    for ch in &folders {
        rollback.actions.push(Action::Create {
            path: ch.path.clone(),
            mode: ch.new_mode.clone(),
            oid: ch.new_oid.clone(),
        });
    }

    if apply {
        let backup = snapshot::create(repo, Some("safety before recovery"))?.snapshot;
        if backup.tree != rollback.current_tree {
            return Err(Error::Operational(
                "Workspace changed during recovery".into(),
            ));
        }
        eprintln!("Pre-recovery snapshot: {}", backup.id);
        for ch in changes.iter().chain(&folders) {
            put_back(repo, &dir, ch)?;
        }
        for ch in original.iter().filter(|ch| started.contains(&ch.path)) {
            if !holds(repo, &dir, &ch.path, &ch.old_mode, &ch.old_oid)? {
                return Err(Error::Operational(
                    "Recovery incomplete; journal retained".into(),
                ));
            }
        }
        fs::remove_file(pending).map_err(journal_error)?;
    }
    Ok(rollback)
}

/// The folders in `folder` and itself, parents first, and the files in them.
fn contents(dir: &Dir, folder: &str) -> Result<(Vec<String>, Vec<String>)> {
    let failed = |e| Error::io(format!("reading {folder}"), e);
    let (mut folders, mut files) = (vec![folder.to_owned()], Vec::new());
    let mut next = 0;
    while let Some(parent) = folders.get(next).cloned() {
        next += 1;
        for entry in dir.read_dir(&parent).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let path = format!("{parent}/{}", entry.file_name().to_string_lossy());
            match entry.file_type().map_err(failed)?.is_dir() {
                true => folders.push(path),
                false => files.push(path),
            }
        }
    }
    Ok((folders, files))
}

/// Whether a folder holds only files that will go and folders that the
/// interrupted restore needed. An empty folder may be the user's.
fn holds_only(
    dir: &Dir,
    folder: &str,
    leaving: &HashSet<String>,
    started: &BTreeSet<&String>,
) -> Result<bool> {
    let (folders, files) = contents(dir, folder)?;
    let needed = |folder: &String| {
        let below = format!("{folder}/");
        started.iter().any(|path| path.starts_with(&below))
    };
    Ok(files.iter().all(|file| leaving.contains(file)) && folders.iter().all(needed))
}

fn put_back(repo: &Repo, dir: &Dir, ch: &Change) -> Result<()> {
    if ch.status == Status::Deleted {
        verify_source(repo, dir, ch)?;
        return delete_file(dir, &ch.path);
    }
    clear_folder(dir, &ch.path)?;
    write_file(repo, dir, &ch.path, &ch.new_mode, &ch.new_oid, ch)
}

/// Removes empty folders at `path`; fails when a file is left in one.
fn clear_folder(dir: &Dir, path: &str) -> Result<()> {
    if !dir.symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    let (folders, _) = contents(dir, path)?;
    for folder in folders.iter().rev() {
        dir.remove_dir(folder)
            .map_err(|e| Error::io(format!("removing the folder {folder}"), e))?;
    }
    Ok(())
}
