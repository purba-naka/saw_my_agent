#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

pub struct TempRepo {
    dir: TempDir,
}

/// `race` puts worktrees next to, not inside, the repository (system temp
/// dir). Remove the ones this repo owns, so test runs don't leak them.
impl Drop for TempRepo {
    fn drop(&mut self) {
        let Ok(out) = Command::new("git")
            .args(["worktree", "list", "--porcelain"])
            .current_dir(self.dir.path())
            .output()
        else {
            return;
        };
        let temp = std::fs::canonicalize(std::env::temp_dir()).ok();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let Some(p) = line.strip_prefix("worktree ") else {
                continue;
            };
            let path = Path::new(p);
            let ours = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("saw-r"));
            let in_temp = path
                .parent()
                .and_then(|d| std::fs::canonicalize(d).ok())
                .is_some_and(|d| Some(d) == temp);
            if ours && in_temp {
                let _ = std::fs::remove_dir_all(path);
            }
        }
    }
}

impl TempRepo {
    pub fn new() -> TempRepo {
        let dir = tempfile::tempdir().unwrap();
        let r = TempRepo { dir };
        r.git(&["init", "-q"]);
        r.git(&["config", "user.email", "t@example.com"]);
        r.git(&["config", "user.name", "tester"]);
        r.git(&["config", "core.autocrlf", "false"]);
        r
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn file(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    pub fn write(&self, rel: &str, content: impl AsRef<[u8]>) {
        let p = self.file(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    pub fn read(&self, rel: &str) -> Vec<u8> {
        fs::read(self.file(rel)).unwrap()
    }

    pub fn exists(&self, rel: &str) -> bool {
        self.file(rel).exists()
    }

    pub fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(self.dir.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    pub fn commit_all(&self, msg: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", msg]);
    }

    /// Everything observable about the user's git state that we promise not to change.
    pub fn user_state(&self) -> Vec<String> {
        vec![
            self.git(&["status", "--porcelain=v1", "-z"]),
            self.git(&["diff", "--cached", "--name-status"]),
            self.git(&["for-each-ref", "refs/heads", "refs/tags"]),
            self.git(&["stash", "list"]),
        ]
    }
}

/// Denies read/list/traverse on `path` with real OS permissions until dropped.
/// Drop always restores access so `TempDir` cleanup works.
pub struct DenyGuard {
    path: PathBuf,
}

impl DenyGuard {
    pub fn new(path: &Path) -> DenyGuard {
        #[cfg(windows)]
        {
            let out = Command::new("icacls")
                .arg(path)
                .args(["/deny", "*S-1-1-0:(RX)"])
                .output()
                .unwrap();
            assert!(out.status.success(), "icacls deny failed: {out:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        }
        DenyGuard {
            path: path.to_path_buf(),
        }
    }
}

impl Drop for DenyGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            let _ = Command::new("icacls")
                .arg(&self.path)
                .args(["/remove:d", "*S-1-1-0"])
                .output();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o755));
        }
    }
}

/// Root bypasses permission checks, so access-denied tests must skip.
pub fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        Command::new("id")
            .arg("-u")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        false
    }
}
