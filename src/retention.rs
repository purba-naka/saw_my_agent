//! Manual retention. The activity lock serializes cooperating writers. A batch
//! without a completion marker must be rolled back before another prune.
use crate::store::Repo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

mod run;

pub use run::run;

const MAX_ITEMS: usize = 10_000;
const LIMIT: u64 = 16 * 1024 * 1024;
const MAX_ID_LEN: usize = 128;
const SHA1_HEX_LEN: usize = 40;
const SHA256_HEX_LEN: usize = 64;
/// Activity log format whose closed sessions may be pruned.
const LOG_VERSION: u64 = 2;
const MS_PER_DAY: u128 = 86_400_000;
/// Symlinks, junctions and other redirecting entries are never followed.
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
#[cfg(unix)]
const PRIVATE_DIR_MODE: u32 = 0o700;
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
                check(m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)?;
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
            b.mode(PRIVATE_DIR_MODE);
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
    const DWORDS: usize = 13;
    // DWORD positions of the fields used here.
    const ATTRIBUTES: usize = 0;
    const VOLUME_SERIAL: usize = 7;
    const LINK_COUNT: usize = 10;
    const INDEX_HIGH: usize = 11;
    const INDEX_LOW: usize = 12;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            handle: *mut std::ffi::c_void,
            info: *mut [u32; DWORDS],
        ) -> i32;
    }
    let mut info = [0; DWORDS];
    // SAFETY: live file handle and writable, DWORD-aligned output of the ABI size.
    if unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    check(info[LINK_COUNT] == 1 && info[ATTRIBUTES] & FILE_ATTRIBUTE_REPARSE_POINT == 0)?;
    Ok((
        info[VOLUME_SERIAL].into(),
        (u64::from(info[INDEX_HIGH]) << u32::BITS) | u64::from(info[INDEX_LOW]),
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
    check(
        matches!(h.len(), SHA1_HEX_LEN | SHA256_HEX_LEN)
            && h.bytes().all(|b| b.is_ascii_hexdigit()),
    )?;
    Ok(h.into())
}
fn valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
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
        if end || e.v != LOG_VERSION || e.session_id != id || e.ts_ms < last || e.ts_ms == 0 {
            return None;
        }
        match (i, e.event.as_str()) {
            (0, name) if name != "SessionStart" => return None,
            // Repeated when a session is resumed or its agent reloads.
            (_, "SessionStart") => {}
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
        check(u128::from(end) + u128::from(days) * MS_PER_DAY < now)?;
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
#[cfg(test)]
use crate::race::common;
#[cfg(test)]
mod tests;
