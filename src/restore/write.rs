use super::*;

pub(super) fn write_file(
    repo: &Repo,
    dir: &Dir,
    rel: &str,
    mode: &str,
    oid: &str,
    ch: &Change,
) -> Result<()> {
    let content = repo.git().run_bytes(&["cat-file", "blob", oid])?;
    verify_source(repo, dir, ch)?;
    let rel_path = Path::new(rel);
    if let Some(parent) = rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        dir.create_dir_all(parent)
            .map_err(|e| Error::io(format!("creating directory for {rel}"), e))?;
    }
    let staging =
        Dir::open_ambient_dir(repo.saw_dir(), ambient_authority()).map_err(journal_error)?;
    let mut file = tempfile::NamedTempFile::new_in(repo.saw_dir())
        .map_err(|e| Error::io("creating restore temporary file", e))?;
    file.write_all(&content)
        .and_then(|_| fail("write"))
        .and_then(|_| file.as_file().sync_all())
        .and_then(|_| fail("sync"))
        .map_err(|e| Error::io("writing restore file", e))?;
    #[cfg(unix)]
    {
        use cap_std::fs::PermissionsExt;
        use std::os::unix::fs::PermissionsExt as _;
        let previous = if ch.status == Status::Added {
            0o600
        } else {
            dir.metadata(rel)
                .map_err(|e| Error::io("reading permissions", e))?
                .permissions()
                .mode()
                & 0o777
        };
        let perm = if mode == "100755" {
            previous | 0o100
        } else {
            previous & !0o111
        };
        fail("chmod")
            .and_then(|_| {
                file.as_file()
                    .set_permissions(fs::Permissions::from_mode(perm))
            })
            .map_err(|e| Error::io("setting permissions", e))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    let tmp = file.into_temp_path();
    let name = tmp
        .file_name()
        .ok_or_else(|| Error::UnsafePath(rel.into()))?;
    fail("verify2").map_err(|e| Error::io("verifying restore source", e))?;
    verify_source(repo, dir, ch)?;
    fail("link")
        .and_then(|_| {
            if ch.status == Status::Added {
                staging.hard_link(name, dir, rel)
            } else {
                staging.rename(name, dir, rel)
            }
        })
        .map_err(|e| Error::io(format!("restoring {rel}"), e))?;
    Ok(())
}

pub(super) fn delete_file(dir: &Dir, rel: &str) -> Result<()> {
    match dir.remove_file(rel) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io(format!("deleting {rel}"), e)),
    }
    let mut parent = Path::new(rel).parent();
    while let Some(d) = parent.filter(|p| !p.as_os_str().is_empty()) {
        if dir.remove_dir(d).is_err() {
            break;
        }
        parent = d.parent();
    }
    Ok(())
}
