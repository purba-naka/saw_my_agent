use std::ffi::OsStr;

use cap_std::fs::{Dir, Metadata, MetadataExt, OpenOptions, OpenOptionsExt};
use serde::Serialize;

use crate::diff::{self, Counts};
use crate::error::{Error, Result};
use crate::store::Repo;

pub const SNAPSHOT_REF_PREFIX: &str = "refs/saw/snapshots/";

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub id: String,
    pub tree: String,
    pub created: u64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Created {
    pub snapshot: Snapshot,
    pub files: usize,
    pub vs_head: Counts,
}

pub(crate) fn sensitive(path: &str) -> bool {
    path.split('/').any(|p| {
        let p = p.to_ascii_lowercase();
        matches!(
            p.as_str(),
            ".env" | "credentials.json" | "id_rsa" | "id_ed25519" | ".npmrc" | ".netrc"
        ) || p.starts_with(".env.")
            || [".pem", ".key", ".p12", ".pfx"]
                .iter()
                .any(|ext| p.ends_with(ext))
    })
}
fn inventory(repo: &Repo, root: &Dir) -> Result<Vec<(String, String)>> {
    let mut entries = vec![];
    let files = repo.git().run(&[
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
        "--deduplicate",
    ])?;
    let mut excluded = 0;
    for path in files.split_terminator('\0') {
        if sensitive(path) {
            excluded += 1;
            continue;
        }
        if path.contains(['\r', '\n', '"', '\\']) {
            return Err(Error::UnsafePath(path.into()));
        }
        let meta = match root.symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(Error::io("snapshot metadata", e)),
        };
        crate::restore::check_path(repo.root(), path)?;
        entries.push((path.to_owned(), file_mode(path, &meta)?.to_owned()));
    }
    if excluded > 0 {
        eprintln!("Warning: {excluded} sensitive paths excluded; not protected by this snapshot")
    }
    Ok(entries)
}
pub(crate) fn tree_from_index(repo: &Repo, base: Option<&str>, records: &str) -> Result<String> {
    repo.ensure_saw_dir()?;
    let dir = tempfile::Builder::new()
        .prefix("tmp-index-")
        .tempdir_in(repo.saw_dir())
        .map_err(|e| Error::io("temporary index", e))?;
    let path = dir.path().join("index");
    let env = [("GIT_INDEX_FILE", path.as_os_str())];
    repo.git()
        .run_env(&["read-tree", base.unwrap_or("--empty")], &env)?;
    repo.git().pipe(
        &["update-index", "-z", "--index-info"],
        &env,
        records.as_bytes(),
    )?;
    Ok(repo.git().run_env(&["write-tree"], &env)?.trim().into())
}
fn file_mode(path: &str, meta: &Metadata) -> Result<&'static str> {
    if !meta.is_file() {
        return Err(Error::UnsafePath(path.into()));
    }
    #[cfg(windows)]
    if meta.file_attributes() & 0x400 != 0 {
        return Err(Error::UnsafePath(path.into()));
    }
    #[cfg(unix)]
    if meta.mode() & 0o111 != 0 {
        return Ok("100755");
    }
    Ok("100644")
}

fn changed() -> Error {
    Error::Operational("Workspace changed during capture".into())
}

fn open_file(root: &Dir, path: &str, mode: &str) -> Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    #[cfg(windows)]
    options.custom_flags(0x0020_0000);
    let file = root
        .open_with(path, &options)
        .map_err(|e| Error::io("snapshot open", e))?;
    let meta = file
        .metadata()
        .map_err(|e| Error::io("snapshot metadata", e))?;
    let current = root
        .symlink_metadata(path)
        .map_err(|e| Error::io("snapshot metadata", e))?;
    if file_mode(path, &meta)? != mode || file_mode(path, &current)? != mode {
        return Err(changed());
    }
    #[cfg(unix)]
    if (meta.dev(), meta.ino()) != (current.dev(), current.ino()) {
        return Err(changed());
    }
    Ok(file.into_std())
}

const BATCH_BYTES: u64 = 4 * 1024 * 1024;

/// Files at or above this size get a stderr warning before they are written
/// to the object store. Snapshots still proceed: the warning is
/// advisory because refusing would leave the user without a restore point.
pub const LARGE_FILE_WARN_BYTES: u64 = 50 * 1024 * 1024;

fn is_large(len: u64) -> bool {
    len >= LARGE_FILE_WARN_BYTES
}

fn parse_time(raw: &str) -> Result<u64> {
    raw.trim()
        .parse()
        .map_err(|_| Error::Operational(format!("unparseable snapshot timestamp: {raw:?}")))
}

/// Timestamp from a raw `committer` ident (`Name <mail> <secs> <tz>`).
/// Git's own date fields print 0 for a missing or malformed date, which would
/// be indistinguishable from the epoch, so the raw ident is parsed instead.
fn ident_time(ident: &str) -> Option<u64> {
    let (_, rest) = ident.rsplit_once('>')?;
    let mut f = rest.split_whitespace();
    let secs = f.next()?.parse().ok()?;
    let tz = f.next()?;
    let tz_ok = tz.len() == 5
        && matches!(tz.as_bytes()[0], b'+' | b'-')
        && tz[1..].bytes().all(|b| b.is_ascii_digit());
    (tz_ok && f.next().is_none()).then_some(secs)
}

fn store_files(repo: &Repo, root: &Dir, files: &[(String, String)]) -> Result<Vec<String>> {
    use std::io::Read;
    let mut ids = Vec::with_capacity(files.len());
    let mut batch = Vec::new();
    let mut size = 0;
    for (path, mode) in files {
        let file = open_file(root, path, mode)?;
        let len = file
            .metadata()
            .map_err(|e| Error::io("snapshot size", e))?
            .len();
        if is_large(len) {
            eprintln!(
                "warning: snapshotting large file {path} ({} MiB); it will be stored in .git/objects",
                len / (1024 * 1024)
            );
        }
        if !batch.is_empty() && (len > BATCH_BYTES - size || batch.len() >= 1024) {
            ids.extend(repo.git().store_blobs(&batch)?);
            batch.clear();
            size = 0;
        }
        if len > BATCH_BYTES {
            ids.push(repo.git().hash_open_file(file, true)?.trim().to_owned());
        } else {
            let mut bytes = Vec::with_capacity(len as usize);
            file.take(len + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| Error::io("reading snapshot file", e))?;
            if bytes.len() as u64 != len {
                return Err(changed());
            }
            batch.push(bytes);
            size += len;
        }
    }
    if !batch.is_empty() {
        ids.extend(repo.git().store_blobs(&batch)?);
    }
    Ok(ids)
}

fn verify_files(repo: &Repo, root: &Dir, files: &[(String, String)], ids: &[String]) -> Result<()> {
    use std::io::Read;
    let mut start = 0;
    while start < files.len() {
        let mut expected = Vec::new();
        let mut input = String::new();
        let mut end = start;
        while end < files.len() && end - start < 1024 {
            let (path, mode) = &files[end];
            let file = open_file(root, path, mode)?;
            let len = file
                .metadata()
                .map_err(|e| Error::io("snapshot size", e))?
                .len();
            if len > BATCH_BYTES {
                if repo.git().hash_open_file(file, false)?.trim() != ids[end] {
                    return Err(changed());
                }
            } else {
                if expected.len() as u64 + len > BATCH_BYTES && end > start {
                    break;
                }
                input.push_str(&ids[end]);
                input.push('\n');
                expected.extend_from_slice(format!("{} blob {len}\n", ids[end]).as_bytes());
                let before = expected.len();
                file.take(len + 1)
                    .read_to_end(&mut expected)
                    .map_err(|e| Error::io("verifying snapshot file", e))?;
                if (expected.len() - before) as u64 != len {
                    return Err(changed());
                }
                expected.push(b'\n');
            }
            end += 1;
        }
        if !input.is_empty() && !repo.git().blobs_match(input.as_bytes(), &expected)? {
            return Err(changed());
        }
        start = end;
    }
    Ok(())
}

pub fn capture_tree(repo: &Repo) -> Result<String> {
    let root = Dir::open_ambient_dir(repo.root(), cap_std::ambient_authority())
        .map_err(|e| Error::io("snapshot root", e))?;
    let files = inventory(repo, &root)?;
    let hashes = store_files(repo, &root, &files)?;
    if files != inventory(repo, &root)? {
        return Err(changed());
    }
    let mut records = String::new();
    for ((path, mode), oid) in files.iter().zip(&hashes) {
        records.push_str(&format!("{mode} {oid}\t{path}\0"));
    }
    verify_files(repo, &root, &files, &hashes)?;
    tree_from_index(repo, None, &records)
}

pub fn create(repo: &Repo, message: Option<&str>) -> Result<Created> {
    let tree = capture_tree(repo)?;
    let head = repo.git().head_commit()?;
    let subject = match message {
        Some(m) if !m.trim().is_empty() => format!("saw snapshot: {}", one_line(m)),
        _ => "saw snapshot".to_string(),
    };
    let ident: [(&str, &OsStr); 4] = [
        ("GIT_AUTHOR_NAME", OsStr::new("saw-my-agent")),
        ("GIT_AUTHOR_EMAIL", OsStr::new("saw-my-agent@localhost")),
        ("GIT_COMMITTER_NAME", OsStr::new("saw-my-agent")),
        ("GIT_COMMITTER_EMAIL", OsStr::new("saw-my-agent@localhost")),
    ];
    let mut args = vec!["commit-tree", tree.as_str()];
    if let Some(h) = head.as_deref() {
        args.push("-p");
        args.push(h);
    }
    args.push("-m");
    args.push(subject.as_str());
    let commit = repo.git().run_env(&args, &ident)?.trim().to_string();
    let base_tree = match head {
        Some(id) => repo.git().commit_tree(&id)?,
        None => repo.git().empty_tree()?,
    };
    let vs_head = diff::counts(&diff::diff_trees(repo.git(), &base_tree, &tree)?);
    let files = repo
        .git()
        .run(&["ls-tree", "-r", "--name-only", &tree])?
        .lines()
        .count();
    let created = parse_time(&repo.git().run(&["show", "-s", "--format=%ct", &commit])?)?;
    publish(repo, &commit)?;
    Ok(Created {
        snapshot: Snapshot {
            id: commit,
            tree,
            created,
            message: subject,
        },
        files,
        vs_head,
    })
}

const LATEST: &str = "refs/saw/latest";

fn publish(repo: &Repo, commit: &str) -> Result<()> {
    let updates =
        format!("update {SNAPSHOT_REF_PREFIX}{commit} {commit}\nupdate {LATEST} {commit}\n");
    repo.git().pipe(
        &["update-ref", "--no-deref", "--stdin"],
        &[],
        updates.as_bytes(),
    )?;
    Ok(())
}

/// All readable snapshots, newest first. Unreadable entries are left out so
/// one damaged ref cannot hide every healthy snapshot; `doctor` reports them
/// via [`list_checked`].
pub fn list(repo: &Repo) -> Result<Vec<Snapshot>> {
    Ok(list_checked(repo)?.0)
}

/// Like [`list`], also returning the ref names of entries that could not be
/// parsed. Fails if `latest` points at such an entry, because silently
/// falling back to another snapshot would change a restore target.
pub fn list_checked(repo: &Repo) -> Result<(Vec<Snapshot>, Vec<String>)> {
    let out = repo.git().run(&[
        "for-each-ref",
        "--sort=-committerdate",
        "--format=%(refname)%00%(objectname)%00%(tree)%00%(committer)%00%(contents:subject)",
        "refs/saw/snapshots",
        LATEST,
    ])?;
    let mut v = Vec::new();
    let mut bad = Vec::new();
    let mut bad_ids = Vec::new();
    let mut latest = None;
    for line in out.lines() {
        let Some((name, fields)) = line.split_once('\0') else {
            continue;
        };
        if name == LATEST {
            latest = fields.split('\0').next();
            continue;
        }
        if !name.starts_with(SNAPSHOT_REF_PREFIX) {
            continue;
        }
        let mut p = fields.splitn(4, '\0');
        let parsed = match (p.next(), p.next(), p.next(), p.next()) {
            (Some(id), Some(tree), Some(ts), Some(msg)) => ident_time(ts).map(|created| Snapshot {
                id: id.to_string(),
                tree: tree.to_string(),
                created,
                message: msg.to_string(),
            }),
            _ => None,
        };
        match parsed {
            Some(s) => v.push(s),
            None => {
                bad.push(name.to_string());
                if let Some(id) = fields.split('\0').next() {
                    bad_ids.push(id.to_string());
                }
            }
        }
    }
    if let Some(l) = latest
        && bad_ids.iter().any(|b| b == l)
    {
        return Err(Error::Operational(format!(
            "latest snapshot {l} is unreadable; run doctor"
        )));
    }
    if let Some(i) = v.iter().position(|s| Some(s.id.as_str()) == latest) {
        v[..=i].rotate_right(1);
    }
    Ok((v, bad))
}

/// Resolves `latest`, a full id, or a unique id prefix.
pub fn resolve(repo: &Repo, id: &str) -> Result<Snapshot> {
    let all = list(repo)?;
    if id == "latest" {
        return all
            .into_iter()
            .next()
            .ok_or_else(|| Error::SnapshotNotFound(id.to_string()));
    }
    if id.is_empty() {
        return Err(Error::SnapshotNotFound(id.to_string()));
    }
    let mut matches: Vec<Snapshot> = all.into_iter().filter(|s| s.id.starts_with(id)).collect();
    match matches.len() {
        0 => Err(Error::SnapshotNotFound(id.to_string())),
        1 => Ok(matches.remove(0)),
        _ => Err(Error::AmbiguousSnapshot(
            id.to_string(),
            matches
                .iter()
                .map(|s| s.id[..s.id.len().min(10)].to_string())
                .collect::<Vec<_>>()
                .join(", "),
        )),
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn short(id: &str) -> &str {
    &id[..id.len().min(7)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_survives_equal_dates_and_reopening() {
        let dir = tempfile::tempdir().unwrap();
        crate::git::Git::init_fixture(dir.path());
        let repo = Repo::open(dir.path()).unwrap();
        let tree = repo.git().empty_tree().unwrap();
        let mut ids = Vec::new();
        for msg in ["a", "b", "c", "d"] {
            let id = repo
                .git()
                .run_env(
                    &[
                        "-c",
                        "user.name=test",
                        "-c",
                        "user.email=test@example.org",
                        "commit-tree",
                        &tree,
                        "-m",
                        msg,
                    ],
                    &[("GIT_COMMITTER_DATE", OsStr::new("1700000000 +0000"))],
                )
                .unwrap();
            ids.push(id.trim().to_owned());
        }
        ids.sort();
        for id in &ids {
            publish(&repo, id).unwrap();
        }
        let reopened = Repo::open(dir.path()).unwrap();
        assert_eq!(list(&reopened).unwrap().len(), 4);
        assert_eq!(resolve(&reopened, "latest").unwrap().id, ids[3]);
        repo.git()
            .run(&["update-ref", "--no-deref", "HEAD", &ids[0]])
            .unwrap();
        assert_eq!(repo.git().head_commit().unwrap().unwrap(), ids[0]);
        let created = create(&repo, None).unwrap();
        assert_eq!(
            repo.git()
                .run(&["rev-parse", &format!("{}^", created.snapshot.id)])
                .unwrap()
                .trim(),
            ids[0]
        );
        assert_eq!(resolve(&repo, "latest").unwrap().id, created.snapshot.id);
    }

    #[test]
    fn large_file_threshold_is_inclusive() {
        assert!(!is_large(0));
        assert!(!is_large(LARGE_FILE_WARN_BYTES - 1));
        assert!(is_large(LARGE_FILE_WARN_BYTES));
        assert!(is_large(u64::MAX));
    }

    #[test]
    fn bad_timestamp_is_an_error_not_epoch() {
        assert_eq!(parse_time("1700000000\n").unwrap(), 1_700_000_000);
        assert_eq!(parse_time("0").unwrap(), 0);
        for bad in ["", "abc", "-5", "1.5"] {
            assert!(matches!(parse_time(bad), Err(Error::Operational(_))));
        }
    }

    #[test]
    fn ident_time_rejects_missing_or_malformed_dates() {
        assert_eq!(
            ident_time("A B <a@b> 1700000000 +0700"),
            Some(1_700_000_000)
        );
        assert_eq!(ident_time("x <x> 0 +0000"), Some(0));
        assert_eq!(ident_time("a <weird> name> 5 -0130"), Some(5));
        for bad in [
            "x <x> ",
            "x <x> 12",
            "x <x> abc +0000",
            "x <x> 1 0000",
            "x <x> 1 +0000 y",
            "no ident",
        ] {
            assert_eq!(ident_time(bad), None, "{bad}");
        }
    }

    #[test]
    fn unreadable_ref_does_not_hide_healthy_snapshots() {
        let t = crate::race::common::TempRepo::new();
        t.write("a", "1");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let good = create(&repo, Some("good")).unwrap().snapshot;
        let tree = good.tree.clone();
        let body = format!("tree {tree}\nauthor x <x> \ncommitter x <x> \n\nbroken\n");
        let path = t.path().join("broken-commit");
        std::fs::write(&path, body).unwrap();
        let broken = t
            .git(&[
                "hash-object",
                "-t",
                "commit",
                "-w",
                "--literally",
                "broken-commit",
            ])
            .trim()
            .to_string();
        t.git(&[
            "update-ref",
            &format!("{SNAPSHOT_REF_PREFIX}broken"),
            &broken,
        ]);

        let (all, bad) = list_checked(&repo).unwrap();
        assert_eq!(all.iter().map(|s| &s.id).collect::<Vec<_>>(), [&good.id]);
        assert_eq!(bad, [format!("{SNAPSHOT_REF_PREFIX}broken")]);
        assert_eq!(resolve(&repo, "latest").unwrap().id, good.id);

        t.git(&["update-ref", LATEST, &broken]);
        assert!(matches!(list(&repo), Err(Error::Operational(_))));
    }
}
