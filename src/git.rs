//! The only module that spawns `git`.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::{Error, MAX_DIAGNOSTIC_BYTES, Result, sanitize_diagnostic};

/// Config forced on every call so snapshots are byte-exact and quiet,
/// regardless of the user's `core.autocrlf` / `core.safecrlf` settings.
const FORCED_CONFIG: [&str; 8] = [
    "-c",
    "core.autocrlf=false",
    "-c",
    "core.safecrlf=false",
    "-c",
    "core.quotepath=false",
    "-c",
    "core.longpaths=true",
];

#[derive(Debug, Clone)]
pub struct Git {
    root: PathBuf,
}

/// Variables removed from every Git call and child command so the caller's
/// environment cannot redirect them to another repository or change how
/// paths and pathspecs are read (`GIT_LITERAL_PATHSPECS=1` would silently
/// empty `:(literal)` lookups, for example).
pub(crate) const ISOLATED_ENV: [&str; 21] = [
    "GIT_DIR",
    "GIT_INDEX_FILE",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_NAMESPACE",
    "GIT_SHALLOW_FILE",
    "GIT_GRAFT_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_INTERNAL_SUPER_PREFIX",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
];

pub(crate) fn isolate_repository(cmd: &mut Command) {
    for key in ISOLATED_ENV {
        cmd.env_remove(key);
    }
}

impl Git {
    pub(crate) fn rev_parse_path(&self, args: &[&str]) -> Result<PathBuf> {
        let value = self.run(args)?;
        let path = value
            .strip_suffix('\n')
            .filter(|p| !p.is_empty())
            .ok_or_else(|| Error::Operational("Invalid Git path response".into()))?;
        Ok(PathBuf::from(path))
    }

    /// Finds the repository containing `path`. Bare repositories are rejected.
    pub fn discover(path: &Path) -> Result<Git> {
        let probe = Git {
            root: path.to_path_buf(),
        };
        let top = match probe.rev_parse_path(&["rev-parse", "--show-toplevel"]) {
            Ok(out) => out,
            Err(Error::Git { code: 128, stderr, .. })
                if (stderr == "fatal: not a git repository (or any of the parent directories): .git"
                    || stderr.starts_with("fatal: not a git repository (or any parent up to mount point "))
                    && path.ancestors().all(|dir| matches!(dir.join(".git").symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)) =>
            {
                return Err(Error::NotARepo(path.to_path_buf()));
            }
            Err(e) => return Err(e),
        };
        Ok(Git { root: top })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn version() -> Result<String> {
        let out = capture(
            Command::new("git").arg("--version").stdin(Stdio::null()),
            None,
            "--version",
        )?;
        if out.code != 0 {
            return Err(Error::Operational("git version probe failed".into()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    pub fn run(&self, args: &[&str]) -> Result<String> {
        self.run_env(args, &[])
    }

    pub fn run_env(&self, args: &[&str], envs: &[(&str, &OsStr)]) -> Result<String> {
        let out = self.exec(args, envs)?;
        String::from_utf8(out.stdout).map_err(|_| {
            Error::Operational("Non-UTF-8 Git output; refusing lossy path conversion".into())
        })
    }

    pub fn run_bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        Ok(self.exec(args, &[])?.stdout)
    }

    /// True if the command exits 0. Spawn failures are still errors.
    pub fn succeeds(&self, args: &[&str]) -> Result<bool> {
        let out = self.raw(args, &[])?;
        Ok(out.code == 0)
    }
    fn raw(&self, args: &[&str], envs: &[(&str, &OsStr)]) -> Result<Captured> {
        let op = subcommand(args)?;
        capture(&mut self.command(args, envs), None, op)
    }
    pub(crate) fn hash_open_file(&self, file: std::fs::File, write: bool) -> Result<String> {
        let mut cmd = self.command(&["hash-object", "--no-filters", "--stdin"], &[]);
        if write {
            cmd.arg("-w");
        }
        let out = capture(cmd.stdin(Stdio::from(file)), None, "hash-object")?;
        if out.code != 0 {
            return Err(Error::Git {
                args: "hash-object --stdin".into(),
                code: out.code,
                stderr: diagnostic(&out.stderr),
            });
        }
        String::from_utf8(out.stdout)
            .map_err(|_| Error::Operational("Invalid Git object ID".into()))
    }

    pub(crate) fn blobs_match(&self, input: &[u8], expected: &[u8]) -> Result<bool> {
        let mut cmd = self.command(&["cat-file", "--batch"], &[]);
        let out = capture(&mut cmd, Some(input), "cat-file")?;
        Ok(out.code == 0 && out.stdout == expected)
    }

    pub(crate) fn store_blobs(&self, blobs: &[Vec<u8>]) -> Result<Vec<String>> {
        use std::io::Write;
        let mut input = Vec::new();
        for (index, bytes) in blobs.iter().enumerate() {
            let mark = index + 1;
            write!(input, "blob\nmark :{mark}\ndata {}\n", bytes.len()).unwrap();
            input.extend_from_slice(bytes);
            writeln!(input, "\nget-mark :{mark}").unwrap();
        }
        input.extend_from_slice(b"done\n");
        let output = self.pipe(&["fast-import", "--quiet", "--done"], &[], &input)?;
        let ids: Vec<_> = output.lines().map(str::to_owned).collect();
        if ids.len() != blobs.len()
            || ids.iter().any(|id| {
                !matches!(id.len(), 40 | 64) || !id.bytes().all(|b| b.is_ascii_hexdigit())
            })
        {
            return Err(Error::Operational("Invalid Git blob response".into()));
        }
        Ok(ids)
    }

    pub fn pipe(&self, args: &[&str], envs: &[(&str, &OsStr)], data: &[u8]) -> Result<String> {
        let op = subcommand(args)?;
        let out = capture(&mut self.command(args, envs), Some(data), op)?;
        if out.code != 0 {
            return Err(Error::Operational(format!(
                "git {} failed; snapshot not verified",
                sanitize_diagnostic(op, 256)
            )));
        }
        String::from_utf8(out.stdout).map_err(|_| Error::Operational("Invalid Git response".into()))
    }
    fn command(&self, args: &[&str], envs: &[(&str, &OsStr)]) -> Command {
        let mut cmd = Command::new("git");
        isolate_repository(&mut cmd);
        cmd.env("LC_ALL", "C")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
            ])
            .args(FORCED_CONFIG)
            .args(args)
            .current_dir(&self.root)
            .stdin(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd
    }

    fn exec(&self, args: &[&str], envs: &[(&str, &OsStr)]) -> Result<Captured> {
        let out = self.raw(args, envs)?;
        if out.code == 0 {
            Ok(out)
        } else {
            Err(Error::Git {
                args: sanitize_diagnostic(&args.join(" "), 1024),
                code: out.code,
                stderr: diagnostic(&out.stderr),
            })
        }
    }

    /// Absolute path of this worktree's git directory.
    pub fn git_dir(&self) -> Result<PathBuf> {
        self.rev_parse_path(&["rev-parse", "--absolute-git-dir"])
    }

    /// Path of a file inside the git directory (for example `index`).
    pub fn git_path(&self, name: &str) -> Result<PathBuf> {
        let p = self.rev_parse_path(&["rev-parse", "--git-path", name])?;
        Ok(if p.is_absolute() {
            p
        } else {
            self.root.join(p)
        })
    }

    pub fn head_commit(&self) -> Result<Option<String>> {
        let args = ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"];
        match self.run(&args) {
            Ok(id) => Ok(Some(id.trim().to_owned())),
            Err(error @ Error::Git { code: 1, .. }) => {
                if matches!(&error, Error::Git { stderr, .. } if !stderr.is_empty()) {
                    return Err(error);
                }
                let target = self.run(&["symbolic-ref", "--no-recurse", "HEAD"])?;
                let target = target.trim_end_matches('\n');
                if !target.starts_with("refs/heads/") {
                    return Err(error);
                }
                self.run(&["check-ref-format", target])?;
                match self.run(&["show-ref", "--verify", "--quiet", target]) {
                    Err(Error::Git {
                        code: 1, stderr, ..
                    }) if stderr.is_empty() => match self.git_path(target)?.symlink_metadata() {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                        Err(e) => Err(Error::io("checking unborn branch", e)),
                        Ok(_) => Err(error),
                    },
                    Ok(_) => Err(error),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }

    pub fn head_tree(&self) -> Result<Option<String>> {
        self.head_commit()?
            .map(|id| self.commit_tree(&id))
            .transpose()
    }

    pub(crate) fn commit_tree(&self, id: &str) -> Result<String> {
        Ok(self
            .run(&["rev-parse", "--verify", &format!("{id}^{{tree}}")])?
            .trim()
            .to_owned())
    }

    /// Unified diff between two trees, as Git would print it. External diff
    /// drivers, textconv and colour are disabled so repository config cannot
    /// run programs or inject escape codes here.
    pub fn diff_patch(&self, a: &str, b: &str) -> Result<String> {
        self.run(&["diff", "--no-ext-diff", "--no-textconv", "--no-color", a, b])
    }

    /// Raw unified diff between two blob IDs. No pathspec is involved, so a
    /// path can never match a directory prefix. Bytes, because file content
    /// need not be UTF-8.
    pub(crate) fn diff_blobs(&self, a: &str, b: &str) -> Result<Vec<u8>> {
        self.run_bytes(&["diff", "--no-ext-diff", "--no-textconv", "--no-color", a, b])
    }

    /// Raw content of a blob.
    pub(crate) fn blob_bytes(&self, oid: &str) -> Result<Vec<u8>> {
        self.run_bytes(&["cat-file", "blob", oid])
    }

    /// Object an exact ref points to, or `None` when the ref does not exist.
    /// Other Git failures (corrupt refs, bad repository) stay errors.
    pub(crate) fn ref_target(&self, reference: &str) -> Result<Option<String>> {
        let out = self.raw(&["show-ref", "--verify", "--quiet", reference], &[])?;
        match out.code {
            0 => {}
            1 if out.stderr.is_empty() => return Ok(None),
            code => {
                return Err(Error::Git {
                    args: sanitize_diagnostic(&format!("show-ref --verify {reference}"), 1024),
                    code,
                    stderr: diagnostic(&out.stderr),
                });
            }
        }
        let oid = self.run(&["show-ref", "--verify", "--hash", reference])?;
        Ok(Some(oid.trim().to_owned()))
    }

    /// Size in bytes of a stored object.
    pub fn object_size(&self, oid: &str) -> Result<u64> {
        let out = self.run(&["cat-file", "-s", oid])?;
        out.trim()
            .parse()
            .map_err(|_| Error::Operational("unexpected object size output".into()))
    }

    /// Object id of the empty tree for this repository's hash algorithm.
    pub fn empty_tree(&self) -> Result<String> {
        Ok(self
            .run(&["hash-object", "-t", "tree", "--stdin"])?
            .trim()
            .to_string())
    }
}

/// First argument (the git subcommand). Empty argument lists are a caller bug
/// and are rejected before anything is spawned.
fn subcommand<'a>(args: &[&'a str]) -> Result<&'a str> {
    args.first()
        .copied()
        .ok_or_else(|| Error::Operational("internal error: empty git argument list".into()))
}

/// Bounded, terminal-safe rendering of git stderr for error messages.
fn diagnostic(stderr: &[u8]) -> String {
    sanitize_diagnostic(String::from_utf8_lossy(stderr).trim(), MAX_DIAGNOSTIC_BYTES)
}

struct Captured {
    code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}
fn capture(cmd: &mut Command, data: Option<&[u8]>, operation: &str) -> Result<Captured> {
    use crate::process::{Managed, Outcome};
    use std::{
        io::{Read, Write},
        sync::mpsc,
        thread,
        time::Duration,
    };
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if data.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut running = Managed::spawn_git(cmd)?;
    fn collect(
        mut stream: impl Read + Send + 'static,
        max: u64,
    ) -> mpsc::Receiver<io::Result<Vec<u8>>> {
        let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut bytes = vec![];
            let r = stream
                .by_ref()
                .take(max + 1)
                .read_to_end(&mut bytes)
                .and_then(|_| io::copy(&mut stream, &mut io::sink()));
            let _ = tx.send(r.map(|_| bytes));
        });
        rx
    }
    let stdout = collect(running.stdout()?, 64 * 1024 * 1024);
    let stderr = collect(running.stderr()?, 64 * 1024);
    let writer = data
        .map(|data| {
            let mut pipe = running.stdin()?;
            let data = data.to_vec();
            let (tx, rx) = mpsc::sync_channel(1);
            thread::spawn(move || {
                let _ = tx.send(pipe.write_all(&data));
            });
            Ok::<_, crate::Error>(rx)
        })
        .transpose()?;
    let limit = if matches!(
        operation,
        "worktree" | "hash-object" | "cat-file" | "update-index" | "write-tree"
    ) {
        120
    } else {
        30
    };
    let outcome = running.wait(Some(Duration::from_secs(limit)))?;
    let Outcome::Exited(code) = outcome else {
        return Err(Error::Operational(format!(
            "git {operation} exceeded its {limit}s deadline; inspect repository state before retrying"
        )));
    };
    let receive = |rx: mpsc::Receiver<io::Result<Vec<u8>>>| {
        rx.recv_timeout(Duration::from_secs(2))
            .map_err(|_| Error::Operational("Git output did not close".into()))?
            .map_err(|e| Error::io("reading Git output", e))
    };
    let stdout = receive(stdout)?;
    let mut stderr = receive(stderr)?;
    stderr.truncate(64 * 1024);
    if stdout.len() > 64 * 1024 * 1024 {
        return Err(Error::Operational("Git output exceeded 64 MiB".into()));
    }
    if let Some(writer) = writer
        && code == 0
    {
        writer
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| Error::Operational("Git input did not close".into()))?
            .map_err(|e| Error::io("writing Git input", e))?;
    }
    Ok(Captured {
        code,
        stdout,
        stderr,
    })
}

#[cfg(test)]
impl Git {
    pub(crate) fn init_fixture(path: &Path) {
        Self { root: path.into() }
            .run(&["init", "-b", "main"])
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn discovery_preserves_metadata_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(Git::discover(dir.path()), Err(Error::NotARepo(_))));
        fs::write(dir.path().join(".git"), "broken").unwrap();
        assert!(
            matches!(Git::discover(dir.path()), Err(Error::Git { code: 128, stderr, .. }) if !stderr.is_empty())
        );
    }

    #[test]
    fn missing_object_and_broken_branch_are_not_unborn() {
        let dir = tempfile::tempdir().unwrap();
        let git = Git {
            root: dir.path().into(),
        };
        git.run(&["init", "-b", "main"]).unwrap();
        assert_eq!(git.head_commit().unwrap(), None);
        let branch = git.git_path("refs/heads/main").unwrap();
        fs::write(&branch, "broken\n").unwrap();
        assert!(git.head_commit().is_err());
        fs::write(branch, "1".repeat(git.empty_tree().unwrap().len())).unwrap();
        assert!(git.head_commit().is_err());
    }

    #[test]
    fn pathspec_and_repository_env_is_removed() {
        let mut cmd = Command::new("git");
        for key in ISOLATED_ENV {
            cmd.env(key, "1");
        }
        isolate_repository(&mut cmd);
        let removed: Vec<_> = cmd.get_envs().filter(|(_, v)| v.is_none()).collect();
        for key in [
            "GIT_LITERAL_PATHSPECS",
            "GIT_GLOB_PATHSPECS",
            "GIT_NOGLOB_PATHSPECS",
            "GIT_ICASE_PATHSPECS",
            "GIT_DIR",
        ] {
            assert!(
                removed.iter().any(|(k, _)| *k == OsStr::new(key)),
                "{key} not removed"
            );
        }
        let git = Git {
            root: PathBuf::from("."),
        };
        let built = git.command(&["status"], &[]);
        assert!(
            built
                .get_envs()
                .any(|(k, v)| k == OsStr::new("GIT_LITERAL_PATHSPECS") && v.is_none())
        );
    }

    #[test]
    fn ref_target_tells_missing_from_present() {
        let dir = tempfile::tempdir().unwrap();
        let git = Git {
            root: dir.path().into(),
        };
        git.run(&["init", "-b", "main"]).unwrap();
        assert_eq!(git.ref_target("refs/saw/x").unwrap(), None);
        let tree = git.empty_tree().unwrap();
        let who = OsStr::new("t");
        let ident = [
            ("GIT_AUTHOR_NAME", who),
            ("GIT_AUTHOR_EMAIL", who),
            ("GIT_COMMITTER_NAME", who),
            ("GIT_COMMITTER_EMAIL", who),
        ];
        let commit = git
            .run_env(&["commit-tree", &tree, "-m", "m"], &ident)
            .unwrap();
        git.run(&["update-ref", "refs/saw/x", commit.trim()])
            .unwrap();
        assert_eq!(
            git.ref_target("refs/saw/x").unwrap().as_deref(),
            Some(commit.trim())
        );
        let outside = tempfile::tempdir().unwrap();
        let broken = Git {
            root: outside.path().into(),
        };
        assert!(
            broken.ref_target("refs/saw/x").is_err(),
            "a Git failure is not a missing ref"
        );
    }

    #[test]
    fn empty_args_are_rejected_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let git = Git {
            root: dir.path().into(),
        };
        assert!(matches!(
            git.pipe(&[], &[], b"x"),
            Err(Error::Operational(_))
        ));
        assert!(matches!(git.run(&[]), Err(Error::Operational(_))));
        assert!(matches!(git.succeeds(&[]), Err(Error::Operational(_))));
    }

    #[test]
    fn git_error_diagnostics_are_sanitized_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let git = Git {
            root: dir.path().into(),
        };
        git.run(&["init", "-b", "main"]).unwrap();
        let bad = format!("MARKER\x1b[31m\x07{}", "z".repeat(20_000));
        let err = git.run(&["rev-parse", "--verify", &bad]).unwrap_err();
        let Error::Git { args, stderr, .. } = &err else {
            panic!("{err:?}");
        };
        let text = err.to_string();
        assert!(text.contains("MARKER"), "{text}");
        assert!(
            !text
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t')
        );
        assert!(args.len() <= 1024 + 32);
        assert!(stderr.len() <= MAX_DIAGNOSTIC_BYTES + 32);
    }
}
