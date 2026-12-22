//! Guard sessions: `guard` and `show` without an ID.

use std::path::Path;

use super::output::{change_line, patch_text, print_changes};
use super::print_json;
use crate::cli::Cli;
use crate::diff;
use crate::error::Result;
use crate::guard;
use crate::snapshot::short;
use crate::store::Repo;
use crate::style::{self, Stream};
use crate::timefmt;

pub(super) fn guard(
    cli: &Cli,
    start: &Path,
    command: &[String],
    timeout: Option<u64>,
) -> Result<i32> {
    let repo = Repo::open(start)?;
    let report = guard::execute(
        &repo,
        start,
        command,
        timeout.map(std::time::Duration::from_secs),
        cli.json,
    )?;
    if cli.json {
        print_json(&report, cli.json_envelope)?;
    } else {
        let c = diff::counts(&report.changes);
        eprintln!();
        let bold = |t: &str| style::paint(style::on(Stream::Err), style::BOLD, t);
        eprintln!(
            "{}: before snap {}  after snap {}",
            bold("guard"),
            short(&report.before.id),
            short(&report.after.id)
        );
        eprintln!(
            "changed: {} modified, {} created, {} deleted (command exit {})",
            c.modified, c.added, c.deleted, report.exit_code
        );
        eprint!("{}", change_line(&report.changes, style::on(Stream::Err)));
        if !report.changes.is_empty() {
            eprintln!(
                "preview undo: saw-my-agent restore {}",
                short(&report.before.id)
            );
        }
    }
    Ok(report.exit_code)
}

pub(super) fn show_last(cli: &Cli, start: &Path, patch: bool) -> Result<i32> {
    let repo = Repo::open(start)?;
    show_last_session(cli, &repo, patch)
}

fn duration_text(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60),
    }
}

fn show_last_session(cli: &Cli, repo: &Repo, patch: bool) -> Result<i32> {
    let Some(session) = guard::last_session(repo)? else {
        if cli.json {
            print_json(&serde_json::Value::Null, cli.json_envelope)?;
        } else {
            println!("No guard session yet. Start one with: saw-my-agent guard -- <command>");
        }
        return Ok(0);
    };
    let before = &session.before;
    let Some(after) = &session.after else {
        if cli.json {
            print_json(&session, cli.json_envelope)?;
        } else {
            println!(
                "The last guard session did not finish (started {}, recovery snapshot {}).",
                timefmt::utc(before.created),
                short(&before.id)
            );
            println!(
                "See what changed since then: saw-my-agent diff {}",
                short(&before.id)
            );
            println!(
                "Undo (preview first):        saw-my-agent restore {}",
                short(&before.id)
            );
        }
        return Ok(0);
    };
    let changes = diff::diff_trees(repo.git(), &before.tree, &after.tree)?;
    let text = if patch {
        Some(patch_text(repo, &before.tree, &after.tree)?)
    } else {
        None
    };
    if cli.json {
        return print_json(
            &serde_json::json!({ "session": session, "changes": changes, "patch": text }),
            cli.json_envelope,
        )
        .map(|()| 0);
    }
    println!(
        "{}: {} -> {} ({})",
        style::paint(style::on(Stream::Out), style::BOLD, "Last guard session"),
        timefmt::utc(before.created),
        timefmt::utc(after.created),
        duration_text(after.created.saturating_sub(before.created))
    );
    if changes.is_empty() {
        println!("No files changed.");
    } else {
        let c = diff::counts(&changes);
        println!(
            "{} file(s) changed: {} modified, {} created, {} deleted",
            changes.len(),
            c.modified,
            c.added,
            c.deleted
        );
        print_changes(&changes);
    }
    match text {
        Some(t) if !t.is_empty() => {
            println!();
            print!("{t}");
        }
        Some(_) => {}
        None if !changes.is_empty() => {
            println!();
            println!("See the content:  saw-my-agent show --patch");
        }
        None => {}
    }
    if !changes.is_empty() {
        println!(
            "Undo (preview):   saw-my-agent restore {}",
            short(&before.id)
        );
        if changes.iter().any(|c| c.letter() == 'A') {
            println!(
                "                  (new files are kept unless you also delete them; see the preview)"
            );
        }
    }
    Ok(0)
}
