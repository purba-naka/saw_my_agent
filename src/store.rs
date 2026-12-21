use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::git::Git;

/// A git repository plus the place where this tool keeps its own state
/// (`<git-dir>/saw`). Nothing is ever written into the working tree.
#[derive(Debug, Clone)]
pub struct Repo {
    git: Git,
    saw_dir: PathBuf,
}

impl Repo {
    pub fn open(path: &Path) -> Result<Repo> {
        let git = Git::discover(path)?;
        let common =
            git.rev_parse_path(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        let saw_dir = common.join("saw");
        Ok(Repo { git, saw_dir })
    }

    /// Read-only: `saw_dir` is derived from this `Git` at open time, so
    /// swapping it would desynchronize `root()` and `saw_dir()`.
    pub fn git(&self) -> &Git {
        &self.git
    }

    pub fn root(&self) -> &Path {
        self.git.root()
    }

    pub fn saw_dir(&self) -> &Path {
        &self.saw_dir
    }

    pub fn ensure_saw_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.saw_dir).map_err(|e| Error::io("creating saw directory", e))
    }
}
