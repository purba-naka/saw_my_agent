//! Retention of run records (`clean --runs`).

use super::{MS_PER_SEC, Run, created_at_ms, io, valid_run_id};
use crate::{Error, Result, store::Repo};
use serde::Serialize;
use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Serialize)]
pub struct RunCleanItem {
    pub id: String,
    pub age_secs: u64,
    pub readable: bool,
    pub active_worktree: bool,
    pub eligible: bool,
    pub removed: bool,
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct RunCleanReport {
    pub applied: bool,
    pub items: Vec<RunCleanItem>,
}

/// Previews (default) or removes (`apply`) run records that are readable,
/// at least `min_age` old, and have no worktree still registered as
/// active for them (which would indicate a crashed, unreviewed run).
/// Removing a run deletes its `.git/saw/runs/<id>/` bookkeeping and its
/// `refs/saw/runs/<id>/*` refs; it does not touch worktrees, and it does
/// not touch the base or per-attempt snapshots under `refs/saw/snapshots/`,
/// which remain visible to `log`/`show`/`restore` on their own.
pub fn clean(repo: &Repo, min_age: Duration, apply: bool) -> Result<RunCleanReport> {
    let root = repo.saw_dir().join("runs");
    let rd = match fs::read_dir(&root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RunCleanReport {
                applied: apply,
                items: Vec::new(),
            });
        }
        Err(e) => return Err(io(e)),
    };
    let active = crate::workspace::active_run_ids(repo)?;
    let now = now_ms();
    let mut items = Vec::new();
    for entry in rd {
        let entry = entry.map_err(io)?;
        let Some(id) = entry.file_name().into_string().ok() else {
            continue;
        };
        if !valid_run_id(&id) {
            continue;
        }
        let path = entry.path();
        if !entry.file_type().map_err(io)?.is_dir() {
            continue;
        }
        let age_secs = created_at_ms(&id).map_or(0, |ms| now.saturating_sub(ms) / MS_PER_SEC);
        let pending = path.join("cleanup.json").try_exists().map_err(io)?;
        let record = if pending { "cleanup.json" } else { "run.json" };
        let readable = fs::read(path.join(record))
            .ok()
            .and_then(|d| serde_json::from_slice::<Run>(&d).ok())
            .is_some_and(|r| r.valid_for(&id));
        let active_worktree = active.contains(&id);
        let eligible = readable && !active_worktree && age_secs >= min_age.as_secs();
        let mut item = RunCleanItem {
            id: id.clone(),
            age_secs,
            readable,
            active_worktree,
            eligible,
            removed: false,
            error: None,
        };
        if apply && eligible {
            match remove_run(repo, &id, &path, pending) {
                Ok(()) => item.removed = true,
                Err(e) => item.error = Some(e.to_string()),
            }
        }
        items.push(item);
    }
    items.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(RunCleanReport {
        applied: apply,
        items,
    })
}

fn remove_run(repo: &Repo, id: &str, dir: &Path, pending: bool) -> Result<()> {
    crate::workspace::failpoint("run-remove")?;
    let marker = dir.join("cleanup.json");
    let record = dir.join("run.json");
    if pending && record.try_exists().map_err(io)? {
        return Err(Error::Operational("Conflicting cleanup records".into()));
    }
    let prefix = format!("refs/saw/runs/{id}/");
    let refs = repo
        .git()
        .run(&["for-each-ref", "--format=%(refname) %(objectname)", &prefix])?;
    let mut deletes = String::new();
    for line in refs.lines() {
        if !line.starts_with(&prefix) {
            return Err(Error::Operational("Unexpected run ref".into()));
        }
        deletes.push_str("delete ");
        deletes.push_str(line);
        deletes.push('\n');
    }
    if !pending {
        fs::rename(&record, &marker).map_err(io)?;
    }
    if !deletes.is_empty() {
        repo.git().pipe(
            &["update-ref", "--no-deref", "--stdin"],
            &[],
            deletes.as_bytes(),
        )?;
    }
    for entry in fs::read_dir(dir).map_err(io)? {
        let entry = entry.map_err(io)?;
        if entry.path() == marker {
            continue;
        }
        if entry.file_type().map_err(io)?.is_dir() {
            fs::remove_dir_all(entry.path()).map_err(io)?;
        } else {
            fs::remove_file(entry.path()).map_err(io)?;
        }
    }
    fs::remove_file(marker).map_err(io)?;
    fs::remove_dir(dir).map_err(io)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
