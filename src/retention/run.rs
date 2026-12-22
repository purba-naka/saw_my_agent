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
    let mut pending = None;
    let mut quarantined = 0u64;
    if let Some(m) = meta(&root)? {
        check(m.is_dir())?;
        for entry in fs::read_dir(&root)? {
            let batch = entry?.path();
            check(meta(&batch)?.is_some_and(|m| m.is_dir()))?;
            let mut done = false;
            for file in fs::read_dir(&batch)? {
                let p = file?.path();
                let f = open(&p)?;
                if p.ends_with("done") {
                    check(bytes(&f)? == b"complete")?;
                    done = true;
                } else if !p.ends_with("manifest") {
                    quarantined = quarantined
                        .checked_add(f.metadata()?.len())
                        .ok_or_else(invalid)?;
                }
            }
            if !done {
                check(pending.is_none())?;
                pending = Some(batch);
            }
        }
    }
    if recover {
        check(days.is_none())?;
        return recover_batch(
            repo,
            dir,
            &pending.ok_or_else(|| io::Error::other("no pending prune"))?,
        );
    }
    let mut items = Vec::new();
    let mut count = 0usize;
    let mut total = 0u64;
    for entry in fs::read_dir(dir)? {
        let p = entry?.path();
        let Some(id) = p
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".jsonl"))
        else {
            continue;
        };
        count = count.checked_add(1).ok_or_else(invalid)?;
        if days.is_some()
            && let Ok(item) = inspect(repo, dir, dir, id, days)
        {
            check(items.len() < MAX_ITEMS)?;
            total = total.checked_add(item.log.len).ok_or_else(invalid)?;
            items.push(item);
        } else if let Ok(Some(m)) = meta(&p)
            && m.is_file()
        {
            total = total.checked_add(m.len()).ok_or_else(invalid)?;
        }
    }
    items.sort_by(|a, b| a.id.cmp(&b.id));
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
        if !cfg!(any(windows, target_os = "linux")) {
            return Err(io::Error::other(
                "safe quarantine requires Windows or Linux",
            ));
        }
        let key = token
            .as_deref()
            .filter(|t| Some(*t) == expected)
            .ok_or_else(|| {
                io::Error::other("missing or stale preview, no eligible logs, or pending recovery")
            })?;
        count = count.checked_sub(plan.items.len()).ok_or_else(invalid)?;
        for item in &plan.items {
            total = total.checked_sub(item.log.len).ok_or_else(invalid)?;
            quarantined = quarantined
                .checked_add(item.log.len)
                .and_then(|n| n.checked_add(item.owner.len))
                .ok_or_else(invalid)?;
        }
        directory(&root)?;
        sync(dir)?;
        let batch = root.join(key);
        check(meta(&batch)?.is_none())?;
        let staging = tempfile::Builder::new().prefix("prune-").tempdir_in(dir)?;
        persist(staging.path(), &staging.path().join("manifest"), &data)?;
        transfer(staging.path(), &batch)?;
        for item in &plan.items {
            for ext in ["jsonl", "owner"] {
                let logs = if ext == "jsonl" { dir } else { &batch };
                check(inspect(repo, logs, dir, &item.id, Some(plan.days))? == *item)?;
                transfer(&path(dir, &item.id, ext), &path(&batch, &item.id, ext))?;
            }
        }
        persist(dir, &batch.join("done"), b"complete")?;
    }
    Ok(
        json!({"logs":count,"bytes":total,"eligible":plan.items.iter().map(|i|&i.id).collect::<Vec<_>>(),"preview_token":token,"applied":apply,"pending_recovery":pending.is_some(),"quarantined_bytes":quarantined,"freed_bytes":0}),
    )
}
