use std::env;
use std::path::PathBuf;

use serde::Serialize;

use crate::Result as R;
use crate::cli::{Cli, Command};
use crate::doctor::{self, Level};
use crate::error::{Error, Result};
use crate::style::{self, Cell, Stream};

mod activity;
mod clean;
mod hook;
mod output;
mod race;
mod session;
mod snapshots;

fn print_json<T: Serialize>(v: &T, envelope: bool) -> R<()> {
    if envelope {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({"schema_version": 1, "data": v}))?
        );
    } else {
        println!("{}", serde_json::to_string_pretty(v)?);
    }
    Ok(())
}

fn start_dir(cli: &Cli) -> Result<PathBuf> {
    match &cli.repo {
        Some(p) => Ok(p.clone()),
        None => env::current_dir().map_err(|e| Error::io("reading current directory", e)),
    }
}

/// Runs a command and returns the process exit code.
pub fn run(cli: &Cli) -> Result<i32> {
    // One token per CLI invocation, created before any work: a Ctrl-C that
    // lands before an operation would otherwise create its own token is
    // still observed instead of silently lost.
    let token = crate::process::Cancellation::new()?;
    crate::process::with_cancellation(token, || dispatch(cli))
}

fn dispatch(cli: &Cli) -> Result<i32> {
    let start = start_dir(cli)?;

    match &cli.command {
        Command::Race {
            prompt,
            agents,
            check,
            setup,
            timeout,
            permission_mode,
        } => race::race(
            cli,
            &start,
            prompt,
            agents,
            check,
            setup,
            *timeout,
            permission_mode,
        ),
        Command::Compare { id } => race::compare(cli, &start, id),
        Command::Adopt { attempt, branch } => race::adopt(cli, &start, attempt, branch),
        Command::Doctor { fix } => doctor_cmd(cli, &start, *fix),
        Command::Init => snapshots::init(cli, &start),
        Command::Snapshot { message } => snapshots::snapshot(cli, &start, message),
        Command::Log { limit, runs } => snapshots::log(cli, &start, *limit, *runs),
        Command::Show { id: None, patch } => session::show_last(cli, &start, *patch),
        Command::Show {
            id: Some(id),
            patch,
        } => snapshots::show(cli, &start, id, *patch),
        Command::Diff { a, b } => snapshots::diff(cli, &start, a, b),
        Command::Recover { apply } => snapshots::recover(cli, &start, *apply),
        Command::Restore {
            expected_tree,
            id,
            paths,
            apply,
            delete_new,
        } => snapshots::restore(cli, &start, expected_tree, id, paths, *apply, *delete_new),
        Command::Clean {
            older_than,
            apply,
            runs,
        } => clean::clean(cli, &start, older_than, *apply, *runs),
        Command::Hook {
            global,
            install,
            uninstall,
            apply,
            print_config,
            status,
            maki,
            payload_file,
        } => hook::hook(
            cli,
            &start,
            *global,
            *install,
            *uninstall,
            *apply,
            *print_config,
            *status,
            *maki,
            payload_file.as_deref(),
        ),
        Command::Activity {
            session,
            text,
            expand,
            changes,
            insights,
            attention,
            storage,
            prune_days,
            apply,
            expected,
            recover_prune,
        } => activity::activity(
            cli,
            &start,
            session,
            *text,
            *expand,
            *changes,
            *insights,
            *attention,
            *storage,
            *prune_days,
            *apply,
            expected,
            *recover_prune,
        ),
        Command::Guard { command, timeout } => session::guard(cli, &start, command, *timeout),
    }
}

/// Exit code for a clean report. Items are `(has_error, eligible, removed)`;
/// any error, or an eligible item left in place by `apply`, is a partial
/// failure (exit 1) so automation cannot miss it.
pub(crate) fn clean_exit(
    applied: bool,
    items: impl IntoIterator<Item = (bool, bool, bool)>,
) -> i32 {
    let failed = items
        .into_iter()
        .any(|(error, eligible, removed)| error || (applied && eligible && !removed));
    i32::from(failed)
}

fn doctor_cmd(cli: &Cli, start: &std::path::Path, fix: bool) -> Result<i32> {
    let checks = doctor::run(start, fix);
    if cli.json {
        print_json(&checks, cli.json_envelope)?;
    } else {
        let level = |l: Level| match l {
            Level::Ok => ("ok", style::GREEN),
            Level::Note => ("note", style::CYAN),
            Level::Warn => ("warn", style::YELLOW),
            Level::Fail => ("FAIL", style::RED),
        };
        if style::on(Stream::Out) {
            let rows: Vec<Vec<Cell>> = checks
                .iter()
                .map(|c| {
                    let (tag, color) = level(c.level);
                    vec![
                        Cell::plain(&c.name),
                        Cell::colored(tag, color),
                        Cell::plain(&c.detail),
                    ]
                })
                .collect();
            print!(
                "{}",
                style::table(true, &["CHECK", "STATUS", "DETAIL"], &rows)
            );
        } else {
            for c in &checks {
                println!("{:<14} {:<5} {}", c.name, level(c.level).0, c.detail);
            }
        }
    }
    Ok(if checks.iter().any(|c| c.level == Level::Fail) {
        2
    } else {
        0
    })
}

#[cfg(test)]
mod tests {
    use super::clean_exit;

    #[test]
    fn clean_exit_flags_partial_failure() {
        assert_eq!(clean_exit(true, []), 0);
        assert_eq!(
            clean_exit(true, [(false, true, true), (false, false, false)]),
            0
        );
        assert_eq!(
            clean_exit(true, [(false, true, true), (true, true, false)]),
            1
        );
        assert_eq!(clean_exit(true, [(false, true, false)]), 1);
        assert_eq!(clean_exit(false, [(false, true, false)]), 0);
        assert_eq!(clean_exit(false, [(true, false, false)]), 1);
    }
}
