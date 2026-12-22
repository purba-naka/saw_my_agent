//! `clean`: retained worktrees and, with `--runs`, run records.

use std::path::Path;

use super::{clean_exit, print_json};
use crate::cli::Cli;
use crate::error::Result;
use crate::lock::Lock;
use crate::store::Repo;
use crate::workspace::{CleanReport, State, Status};

pub(super) fn clean(
    cli: &Cli,
    start: &Path,
    older_than: &Option<String>,
    apply: bool,
    runs: bool,
) -> Result<i32> {
    let repo = Repo::open(start)?;
    let _lock = Lock::acquire(repo.saw_dir())?;
    let min_age = older_than
        .as_deref()
        .map(crate::workspace::parse_age)
        .transpose()?
        .unwrap_or_default();
    let failed = if runs {
        let report = crate::race::clean(&repo, min_age, apply)?;
        if cli.json {
            print_json(&report, cli.json_envelope)?;
        } else {
            print_run_clean_report(&report);
        }
        clean_exit(
            report.applied,
            report
                .items
                .iter()
                .map(|i| (i.error.is_some(), i.eligible, i.removed)),
        )
    } else {
        let report = crate::workspace::clean(&repo, min_age, apply)?;
        if cli.json {
            print_json(&report, cli.json_envelope)?;
        } else {
            print_clean_report(&report);
        }
        clean_exit(
            report.applied,
            report
                .items
                .iter()
                .map(|i| (i.error.is_some(), i.eligible, i.removed)),
        )
    };
    Ok(failed)
}

fn print_clean_report(report: &CleanReport) {
    if report.items.is_empty() {
        println!("no registered worktrees");
        return;
    }
    for item in &report.items {
        let verdict: String = if item.removed {
            "removed".into()
        } else if let Some(e) = &item.error {
            format!("error: {e}")
        } else if item.status == Status::Missing {
            "already gone (stale registry entry)".into()
        } else if item.status != Status::Verified {
            "skipped: ownership not verified; remove manually if intentional".into()
        } else if item.state != State::Finished {
            "skipped: run still active or was interrupted; inspect before removing".into()
        } else if item.eligible {
            if report.applied {
                "eligible but not removed".into()
            } else {
                "eligible (dry run; pass --apply)".into()
            }
        } else {
            "skipped: younger than --older-than".into()
        };
        print_clean_line(item, &verdict);
    }
    if !report.applied {
        println!("(dry run; pass --apply to remove eligible worktrees)");
    }
}

fn print_clean_line(item: &crate::workspace::CleanItem, verdict: &str) {
    println!(
        "{}/{}  {}  age={}s  {verdict}",
        item.run_id,
        item.attempt,
        item.path.display(),
        item.age_secs
    );
}

fn print_run_clean_report(report: &crate::race::RunCleanReport) {
    if report.items.is_empty() {
        println!("no run records");
        return;
    }
    for item in &report.items {
        let verdict: String = if item.removed {
            "removed".into()
        } else if let Some(e) = &item.error {
            format!("error: {e}")
        } else if !item.readable {
            "skipped: unreadable or corrupt run record; remove manually if intentional".into()
        } else if item.active_worktree {
            "skipped: has an active (possibly crashed) worktree; inspect before removing".into()
        } else if item.eligible {
            if report.applied {
                "eligible but not removed".into()
            } else {
                "eligible (dry run; pass --apply)".into()
            }
        } else {
            "skipped: younger than --older-than".into()
        };
        println!("{}  age={}s  {verdict}", item.id, item.age_secs);
    }
    if !report.applied {
        println!("(dry run; pass --apply to remove eligible run records)");
    }
}
