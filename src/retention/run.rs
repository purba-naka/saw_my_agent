use super::*;
use crate::{
    error::{Error, Result},
    lock::Lock,
};

pub fn run(
    repo: &Repo,
    days: Option<u64>,
    apply: bool,
    recover: bool,
    expected: Option<&str>,
) -> Result<Value> {
    let dir = repo.saw_dir().join("activity");
    let err = |e| Error::io("activity retention", e);
    for folder in [repo.saw_dir(), &dir] {
        match meta(folder).map_err(err)? {
            Some(m) if m.is_dir() => {}
            None if !apply && !recover => {
                return Ok(
                    json!({"logs":0,"bytes":0,"eligible":[],"preview_token":null,"applied":false,"pending_recovery":false,"quarantined_bytes":0,"freed_bytes":0}),
                );
            }
            _ => return Err(err(invalid())),
        }
    }
    if !apply && !recover {
        return execute(repo, &dir, days, false, false, None).map_err(err);
    }
    let lock = dir.join("lock");
    if meta(&lock).map_err(err)?.is_some() {
        open(&lock).map_err(err)?;
    }
    let _lock = Lock::acquire(&dir)?;
    execute(repo, &dir, days, apply, recover, expected).map_err(err)
}
fn execute(
    repo: &Repo,
    dir: &Path,
    days: Option<u64>,
    apply: bool,
    recover: bool,
    expected: Option<&str>,
) -> io::Result<Value> {
    let root = dir.join("quarantine");
    let Quarantine {
        pending,
        bytes: quarantined,
    } = scan_quarantine(&root)?;
    if recover {
        check(days.is_none())?;
        return recover_batch(
            repo,
            dir,
            &pending.ok_or_else(|| io::Error::other("no pending prune"))?,
        );
    }
    let (items, mut totals) = survey(repo, dir, days, quarantined)?;
    let plan = Plan {
        days: days.unwrap_or_default(),
        items,
    };
    let data = serde_json::to_vec(&plan)?;
    check(data.len() as u64 <= LIMIT)?;
    let token = if plan.items.is_empty() || pending.is_some() {
        None
    } else {
        Some(hash(repo, &data)?)
    };
    if apply {
        let key = authorize(token.as_deref(), expected)?;
        // Checked before anything is written, so bad arithmetic cannot strand a batch.
        totals.move_to_quarantine(&plan.items)?;
        quarantine(repo, dir, &root, key, &plan, &data)?;
    }
    Ok(
        json!({"logs":totals.logs,"bytes":totals.bytes,"eligible":plan.items.iter().map(|i|&i.id).collect::<Vec<_>>(),"preview_token":token,"applied":apply,"pending_recovery":pending.is_some(),"quarantined_bytes":totals.quarantined,"freed_bytes":0}),
    )
}

/// What earlier prunes left behind.
struct Quarantine {
    /// The one batch without a completion marker, if any.
    pending: Option<PathBuf>,
    bytes: u64,
}

fn scan_quarantine(root: &Path) -> io::Result<Quarantine> {
    let mut found = Quarantine {
        pending: None,
        bytes: 0,
    };
    if let Some(m) = meta(root)? {
        check(m.is_dir())?;
        for entry in fs::read_dir(root)? {
            let batch = entry?.path();
            check(meta(&batch)?.is_some_and(|m| m.is_dir()))?;
            if !scan_batch(&batch, &mut found.bytes)? {
                check(found.pending.is_none())?;
                found.pending = Some(batch);
            }
        }
    }
    Ok(found)
}

/// Adds the batch's file sizes to `bytes`; returns whether it was completed.
fn scan_batch(batch: &Path, bytes_so_far: &mut u64) -> io::Result<bool> {
    let mut done = false;
    for file in fs::read_dir(batch)? {
        let p = file?.path();
        let f = open(&p)?;
        if p.ends_with("done") {
            check(bytes(&f)? == b"complete")?;
            done = true;
        } else if !p.ends_with("manifest") {
            *bytes_so_far = bytes_so_far
                .checked_add(f.metadata()?.len())
                .ok_or_else(invalid)?;
        }
    }
    Ok(done)
}

/// The counters reported to the user.
struct Totals {
    logs: usize,
    bytes: u64,
    quarantined: u64,
}

impl Totals {
    fn move_to_quarantine(&mut self, items: &[Item]) -> io::Result<()> {
        self.logs = self.logs.checked_sub(items.len()).ok_or_else(invalid)?;
        for item in items {
            self.bytes = self.bytes.checked_sub(item.log.len).ok_or_else(invalid)?;
            self.quarantined = self
                .quarantined
                .checked_add(item.log.len)
                .and_then(|n| n.checked_add(item.owner.len))
                .ok_or_else(invalid)?;
        }
        Ok(())
    }
}

/// Counts the logs in `dir` and collects, sorted by id, those eligible for pruning.
fn survey(
    repo: &Repo,
    dir: &Path,
    days: Option<u64>,
    quarantined: u64,
) -> io::Result<(Vec<Item>, Totals)> {
    let mut items = Vec::new();
    let mut totals = Totals {
        logs: 0,
        bytes: 0,
        quarantined,
    };
    for entry in fs::read_dir(dir)? {
        let p = entry?.path();
        let Some(id) = p
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".jsonl"))
        else {
            continue;
        };
        totals.logs = totals.logs.checked_add(1).ok_or_else(invalid)?;
        if days.is_some()
            && let Ok(item) = inspect(repo, dir, dir, id, days)
        {
            check(items.len() < MAX_ITEMS)?;
            totals.bytes = totals.bytes.checked_add(item.log.len).ok_or_else(invalid)?;
            items.push(item);
        } else if let Ok(Some(m)) = meta(&p)
            && m.is_file()
        {
            totals.bytes = totals.bytes.checked_add(m.len()).ok_or_else(invalid)?;
        }
    }
    items.sort_by(|a, b| a.id.cmp(&b.id));
    Ok((items, totals))
}

/// Applying needs a supported platform and the token of the current preview.
fn authorize<'a>(token: Option<&'a str>, expected: Option<&str>) -> io::Result<&'a str> {
    if !cfg!(any(windows, target_os = "linux")) {
        return Err(io::Error::other(
            "safe quarantine requires Windows or Linux",
        ));
    }
    token.filter(|t| Some(*t) == expected).ok_or_else(|| {
        io::Error::other("missing or stale preview, no eligible logs, or pending recovery")
    })
}

/// Publishes the manifest as a new batch, moves the planned files into it and
/// marks it done. An interruption leaves a batch that `recover` can roll back.
fn quarantine(
    repo: &Repo,
    dir: &Path,
    root: &Path,
    key: &str,
    plan: &Plan,
    data: &[u8],
) -> io::Result<()> {
    directory(root)?;
    sync(dir)?;
    let batch = root.join(key);
    check(meta(&batch)?.is_none())?;
    let staging = tempfile::Builder::new().prefix("prune-").tempdir_in(dir)?;
    persist(staging.path(), &staging.path().join("manifest"), data)?;
    transfer(staging.path(), &batch)?;
    for item in &plan.items {
        move_item(repo, dir, &batch, item, plan.days)?;
    }
    persist(dir, &batch.join("done"), b"complete")
}

/// Moves the log, then the owner file, re-inspecting the item before each move.
fn move_item(repo: &Repo, dir: &Path, batch: &Path, item: &Item, days: u64) -> io::Result<()> {
    for ext in ["jsonl", "owner"] {
        // After the first move the log is already in the batch.
        let logs = if ext == "jsonl" { dir } else { batch };
        check(inspect(repo, logs, dir, &item.id, Some(days))? == *item)?;
        transfer(&path(dir, &item.id, ext), &path(batch, &item.id, ext))?;
    }
    Ok(())
}
