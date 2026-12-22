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
