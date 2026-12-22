//! `race`, `compare` and `adopt`.

use std::path::Path;

use super::print_json;
use crate::cli::Cli;
use crate::error::Result;
use crate::lock::Lock;
use crate::store::Repo;

// One parameter per command-line flag of this subcommand.
#[allow(clippy::too_many_arguments)]
pub(super) fn race(
    cli: &Cli,
    start: &Path,
    prompt: &str,
    agents: &[String],
    check: &Option<String>,
    setup: &Option<String>,
    timeout: Option<u64>,
    permission_mode: &Option<String>,
) -> Result<i32> {
    let repo = Repo::open(start)?;
    let _lock = Lock::acquire(repo.saw_dir())?;
    let run = crate::race::execute(
        &repo,
        agents,
        prompt,
        setup.as_deref(),
        check.as_deref(),
        timeout.map(std::time::Duration::from_secs),
        permission_mode.as_deref(),
    )?;
    if cli.json {
        print_json(&run, cli.json_envelope)?
    } else {
        run.display()
    }
    Ok(run.exit_code())
}

pub(super) fn compare(cli: &Cli, start: &Path, id: &Option<String>) -> Result<i32> {
    let run = crate::race::load(&Repo::open(start)?, id.as_deref())?;
    if cli.json {
        print_json(&run, cli.json_envelope)?
    } else {
        run.display()
    }
    Ok(0)
}

pub(super) fn adopt(
    cli: &Cli,
    start: &Path,
    attempt: &str,
    branch: &Option<String>,
) -> Result<i32> {
    let repo = Repo::open(start)?;
    let _lock = Lock::acquire(repo.saw_dir())?;
    let name = crate::race::adopt(&repo, attempt, branch.as_deref())?;
    if cli.json {
        print_json(&serde_json::json!({"branch":name}), cli.json_envelope)?
    } else {
        println!("Created branch {name} (not checked out)")
    }
    Ok(0)
}
