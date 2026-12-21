//! Manual retention. The activity lock serializes cooperating writers. A batch
//! without a completion marker must be rolled back before another prune.
use crate::{
    error::{Error, Result},
    lock::Lock,
    store::Repo,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_ITEMS: usize = 10_000;
const LIMIT: u64 = 16 * 1024 * 1024;
fn invalid() -> io::Error {
    io::Error::other("unsafe or changed activity state; check prune quarantine")
}
fn check(ok: bool) -> io::Result<()> {
    if ok { Ok(()) } else { Err(invalid()) }
}
fn meta(path: &Path) -> io::Result<Option<Metadata>> {
    match path.symlink_metadata() {
        Ok(m) => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                check(m.file_attributes() & 0x400 == 0)?;
            }
            check(!m.is_symlink())?;
            Ok(Some(m))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}
fn directory(path: &Path) -> io::Result<()> {
    if let Some(m) = meta(path)? {
        check(m.is_dir())?;
    } else {
        let b = fs::DirBuilder::new();
        #[cfg(unix)]
        let mut b = b;
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            b.mode(0o700);
        }
        b.create(path)?;
    }
    Ok(())
}
#[cfg(unix)]
fn identity(f: &File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = f.metadata()?;
    check(m.nlink() == 1)?;
    Ok((m.dev(), m.ino()))
}
#[cfg(windows)]
fn identity(f: &File) -> io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    // BY_HANDLE_FILE_INFORMATION consists of 13 DWORDs. std's link count
    // and file index accessors are unstable; windows-sys lacks Storage features.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(handle: *mut std::ffi::c_void, info: *mut [u32; 13]) -> i32;
    }
    let mut info = [0; 13];
    // SAFETY: live file handle and writable, DWORD-aligned output of the ABI size.
    if unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    check(info[10] == 1 && info[0] & 0x400 == 0)?;
    Ok((
        info[7].into(),
        (u64::from(info[11]) << 32) | u64::from(info[12]),
    ))
}
fn open(p: &Path) -> io::Result<File> {
    check(meta(p)?.is_some_and(|m| m.is_file()))?;
    let f = File::open(p)?;
    identity(&f)?;
    Ok(f)
}
fn bytes(f: &File) -> io::Result<Vec<u8>> {
    check(f.metadata()?.len() <= LIMIT)?;
    let mut data = Vec::new();
    f.take(LIMIT + 1).read_to_end(&mut data)?;
    check(data.len() as u64 <= LIMIT)?;
    Ok(data)
}
fn hash(repo: &Repo, data: &[u8]) -> io::Result<String> {
    let mut f = tempfile::tempfile()?;
    f.write_all(data)?;
    f.rewind()?;
    let h = repo
        .git()
        .hash_open_file(f, false)
        .map_err(io::Error::other)?;
    let h = h.trim();
    check(matches!(h.len(), 40 | 64) && h.bytes().all(|b| b.is_ascii_hexdigit()))?;
    Ok(h.into())
}
fn valid(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
#[derive(Deserialize)]
struct Event {
    v: u64,
    event: String,
    session_id: String,
    ts_ms: u64,
}
fn closed(data: &[u8], id: &str) -> Option<u64> {
    let mut end = false;
    let mut last = 0;
    for (i, line) in data.strip_suffix(b"\n")?.split(|b| *b == b'\n').enumerate() {
        let e: Event = serde_json::from_slice(line).ok()?;
        if end || e.v != 2 || e.session_id != id || e.ts_ms < last || e.ts_ms == 0 {
            return None;
        }
        match (i, e.event.as_str()) {
            (0, "SessionStart") => {}
            (0, _) => return None,
            (_, "SessionEnd") => end = true,
            (_, "PreToolUse" | "PostToolUse" | "PostToolUseFailure") => {
                let call: crate::activity::Entry = serde_json::from_slice(line).ok()?;
                if call.tool.is_empty() || call.call_id.is_none() {
                    return None;
                }
            }
            (_, "SubagentStart" | "SubagentStop") => {
                serde_json::from_slice::<crate::activity::Lifecycle>(line).ok()?;
            }
            _ => return None,
        }
        last = e.ts_ms;
    }
    end.then_some(last)
}
#[derive(Serialize, Deserialize, PartialEq, Debug)]
struct Proof {
    file: (u64, u64),
    modified: SystemTime,
    len: u64,
}
fn proof(f: &File) -> io::Result<Proof> {
    let m = f.metadata()?;
    Ok(Proof {
        file: identity(f)?,
        modified: m.modified()?,
        len: m.len(),
    })
}
#[derive(Serialize, Deserialize, PartialEq, Debug)]
struct Item {
    id: String,
    log: Proof,
    owner: Proof,
    digest: String,
}
fn path(dir: &Path, id: &str, ext: &str) -> PathBuf {
    dir.join(format!("{id}.{ext}"))
}
fn inspect(
    repo: &Repo,
    log_dir: &Path,
    owner_dir: &Path,
    id: &str,
    days: Option<u64>,
) -> io::Result<Item> {
    check(valid(id))?;
    let owner = open(&path(owner_dir, id, "owner"))?;
    check(bytes(&owner)? == id.as_bytes())?;
    let f = open(&path(log_dir, id, "jsonl"))?;
    let log = proof(&f)?;
    let data = bytes(&f)?;
    let end = closed(&data, id).ok_or_else(invalid)?;
    if let Some(days) = days {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis();
        check(u128::from(end) + u128::from(days) * 86400000 < now)?;
    }
    check(data.len() as u64 == log.len)?;
    let digest = hash(repo, &data)?;
    check(log == proof(&f)?)?;
    Ok(Item {
        id: id.into(),
        log,
        owner: proof(&owner)?,
        digest,
    })
}
#[derive(Serialize, Deserialize)]
struct Plan {
    days: u64,
    #[serde(deserialize_with = "bounded_items")]
    items: Vec<Item>,
}
fn bounded_items<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Vec<Item>, D::Error> {
    struct Items;
    impl<'de> serde::de::Visitor<'de> for Items {
        type Value = Vec<Item>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("bounded prune items")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Vec<Item>, A::Error> {
            let mut items = Vec::new();
            while let Some(item) = seq.next_element()? {
                if items.len() >= MAX_ITEMS {
                    return Err(serde::de::Error::custom("too many prune items"));
                }
                items.push(item);
            }
            Ok(items)
        }
    }
    d.deserialize_seq(Items)
}
// Stage outside published batches to avoid stray files on interruption.
fn persist(stage: &Path, p: &Path, data: &[u8]) -> io::Result<()> {
    let mut f = tempfile::NamedTempFile::new_in(stage)?;
    f.write_all(data)?;
    f.as_file().sync_all()?;
    transfer(&f.into_temp_path(), p)
}
fn sync(_dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(_dir)?.sync_all()?;
    Ok(())
}
// No clobber even if an unrelated writer creates a destination after validation.
fn transfer(src: &Path, dst: &Path) -> io::Result<()> {
    check(meta(dst)?.is_none())?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
        }
        let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
        // Write-through is not a directory fsync or a power-loss guarantee.
        const MOVEFILE_WRITE_THROUGH: u32 = 8;
        // SAFETY: both buffers are terminated and live for the call.
        if unsafe {
            MoveFileExW(
                wide(src).as_ptr(),
                wide(dst).as_ptr(),
                MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(unix)]
    {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt;
            let from = std::ffi::CString::new(src.as_os_str().as_bytes())?;
            let to = std::ffi::CString::new(dst.as_os_str().as_bytes())?;
            // SAFETY: both paths remain valid C strings throughout this call.
            if unsafe {
                libc::renameat2(
                    libc::AT_FDCWD,
                    from.as_ptr(),
                    libc::AT_FDCWD,
                    to.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            return Err(io::Error::other(
                "safe quarantine requires Windows or Linux",
            ));
        }
        sync(dst.parent().ok_or_else(invalid)?)?;
        sync(src.parent().ok_or_else(invalid)?)?;
    }
    Ok(())
}
fn recover_batch(repo: &Repo, dir: &Path, batch: &Path) -> io::Result<Value> {
    let data = bytes(&open(&batch.join("manifest"))?)?;
    let token = hash(repo, &data)?;
    check(batch.ends_with(&token))?;
    let plan: Plan = serde_json::from_slice(&data)?;
    // The unique proved location of each file journals progress across retries.
    let mut moves = Vec::new();
    let mut identities = std::collections::HashSet::new();
    check(!plan.items.is_empty())?;
    for item in plan.items.iter().rev() {
        check(
            valid(&item.id)
                && identities.insert(item.log.file)
                && identities.insert(item.owner.file),
        )?;
        let locate = |ext| -> io::Result<&Path> {
            let here = meta(&path(dir, &item.id, ext))?.is_some();
            let there = meta(&path(batch, &item.id, ext))?.is_some();
            check(here != there)?;
            Ok(if here { dir } else { batch })
        };
        let logs = locate("jsonl")?;
        let owners = locate("owner")?;
        check(inspect(repo, logs, owners, &item.id, None)? == *item)?;
        for (from, ext) in [(owners, "owner"), (logs, "jsonl")] {
            if from == batch {
                moves.push((
                    path(batch, &item.id, ext),
                    path(dir, &item.id, ext),
                    if ext == "owner" {
                        &item.owner
                    } else {
                        &item.log
                    },
                ));
            }
        }
    }
    let restored = moves.len();
    let entries = fs::read_dir(batch)?.try_fold(0usize, |n, e| {
        e?;
        n.checked_add(1).ok_or_else(invalid)
    })?;
    check(entries == restored.checked_add(1).ok_or_else(invalid)?)?;
    for (src, dst, expected) in moves {
        check(proof(&open(&src)?)? == *expected)?;
        transfer(&src, &dst)?;
    }
    // Repeat barriers when a previous attempt moved the last file but failed to sync.
    sync(dir)?;
    sync(batch)?;
    check(fs::read_dir(batch)?.count() == 1)?;
    let retired = tempfile::tempdir_in(dir)?;
    transfer(batch, &retired.path().join("recovered"))?;
    Ok(json!({"recovered_files":restored}))
}

/// Call under the activity lock before writing either log or owner.
#[allow(dead_code)]
pub(crate) fn ensure_no_pending(dir: &Path) -> io::Result<()> {
    let root = dir.join("quarantine");
    if let Some(m) = meta(&root)? {
        check(m.is_dir())?;
        for entry in fs::read_dir(root)? {
            let batch = entry?.path();
            check(meta(&batch)?.is_some_and(|m| m.is_dir()))?;
            check(bytes(&open(&batch.join("done"))?)? == b"complete")?;
        }
    }
    Ok(())
}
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

#[cfg(test)]
use crate::race::common;
#[cfg(test)]
mod tests {
    use super::*;
    fn setup() -> (common::TempRepo, Repo, PathBuf) {
        let tmp = common::TempRepo::new();
        let repo = Repo::open(tmp.path()).unwrap();
        let dir = repo.saw_dir().join("activity");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.owner"), "a").unwrap();
        fs::write(
            dir.join("a.jsonl"),
            concat!(
                r#"{"v":2,"session_id":"a","event":"SessionStart","ts_ms":1}"#,
                "\n",
                r#"{"v":2,"session_id":"a","event":"SessionEnd","ts_ms":2}"#,
                "\n"
            ),
        )
        .unwrap();
        (tmp, repo, dir)
    }
    fn preview(repo: &Repo) -> Value {
        run(repo, Some(1), false, false, None).unwrap()
    }
    #[test]
    fn reject_unproven() {
        let (_tmp, r, d) = setup();
        let p = d.join("a.jsonl");
        let data = fs::read_to_string(&p).unwrap();
        for bad in [
            data.replace("SessionEnd", "PreToolUse"),
            data.replace("SessionEnd", "Future"),
            data.replace("\"v\":2", "\"v\":1"),
            data.replace("\"a\"", "\"b\""),
            format!("{data}bad\n"),
            data.repeat(2),
        ] {
            assert_eq!(closed(bad.as_bytes(), "a"), None);
        }
        fs::write(d.join("a.owner"), "a\n").unwrap();
        assert!(preview(&r)["preview_token"].is_null());
        fs::write(d.join("a.owner"), "a").unwrap();
        fs::hard_link(p, d.join("other")).unwrap();
        assert!(preview(&r)["preview_token"].is_null());
    }
    #[test]
    fn append_replacement_and_repeat() {
        let (_tmp, r, d) = setup();
        let p = d.join("a.jsonl");
        let data = fs::read(&p).unwrap();
        let v = preview(&r);
        let token = Some(v["preview_token"].as_str().unwrap());
        let apply = || run(&r, Some(1), true, false, token);
        File::options()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"bad")
            .unwrap();
        assert!(apply().is_err());
        fs::rename(&p, d.join("old")).unwrap();
        fs::write(&p, data).unwrap();
        assert!(apply().is_err());
        let v = preview(&r);
        let token = v["preview_token"].as_str();
        let result = run(&r, Some(1), true, false, token).unwrap();
        assert!(result["quarantined_bytes"].as_u64().unwrap() > 0);
        assert!(!p.exists());
        assert!(run(&r, Some(1), true, false, token).is_err());
    }
    #[test]
    fn batch_preflight_and_retry_ignore_age() {
        let (_tmp, r, d) = setup();
        let data = fs::read_to_string(d.join("a.jsonl")).unwrap();
        fs::write(d.join("b.jsonl"), data.replace("\"a\"", "\"b\"")).unwrap();
        fs::write(d.join("b.owner"), "b").unwrap();
        let v = preview(&r);
        let key = v["preview_token"].as_str().unwrap();
        let report = run(&r, Some(1), true, false, Some(key)).unwrap();
        assert_eq!(report["bytes"], 0);
        assert_eq!(report["quarantined_bytes"], 2 * (data.len() + 1));
        ensure_no_pending(&d).unwrap();
        let old = d.join("quarantine").join(key);
        fs::remove_file(old.join("done")).unwrap();
        let manifest = old.join("manifest");
        let mut plan: Plan = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        plan.days = u64::MAX;
        let bytes = serde_json::to_vec(&plan).unwrap();
        fs::write(manifest, &bytes).unwrap();
        let b = old.with_file_name(hash(&r, &bytes).unwrap());
        fs::rename(old, &b).unwrap();
        let recover = || run(&r, None, false, true, None);
        fs::write(d.join("a.owner"), "conflict").unwrap();
        assert!(recover().is_err());
        assert!(b.join("b.jsonl").exists() && b.join("b.owner").exists());
        fs::remove_file(d.join("a.owner")).unwrap();
        for name in ["b.owner", "b.jsonl", "a.owner"] {
            transfer(&b.join(name), &d.join(name)).unwrap();
        }
        assert!(ensure_no_pending(&d).is_err());
        assert_eq!(recover().unwrap()["recovered_files"], 1);
        ensure_no_pending(&d).unwrap();
        assert_eq!(fs::read_to_string(d.join("a.jsonl")).unwrap(), data);
    }
    #[test]
    fn interrupted_and_partial_recovery() {
        let (_tmp, r, d) = setup();
        let v = preview(&r);
        let key = v["preview_token"].as_str().unwrap();
        run(&r, Some(1), true, false, Some(key)).unwrap();
        let b = d.join("quarantine").join(key);
        fs::remove_file(b.join("done")).unwrap();
        let recover = || run(&r, None, false, true, None);
        let log = d.join("a.jsonl");
        fs::write(&log, "new").unwrap();
        assert!(recover().is_err());
        assert_eq!(fs::read(&log).unwrap(), b"new");
        fs::remove_file(&log).unwrap();
        fs::rename(b.join("a.owner"), d.join("a.owner")).unwrap();
        assert!(run(&r, Some(1), true, false, Some(key)).is_err());
        recover().unwrap();
        assert!(log.exists());
        assert!(recover().is_err());
    }
}
