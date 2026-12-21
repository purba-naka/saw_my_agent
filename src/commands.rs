use std::env;
use std::path::PathBuf;
use std::time::Instant;

use serde::Serialize;

use crate::cli::{Cli, Command};
use crate::diff::{self, Change};
use crate::doctor::{self, Level};
use crate::error::{Error, Result};
use crate::lock::Lock;
use crate::restore::{self, Action};
use crate::snapshot::{self, short};
use crate::store::Repo;
use crate::timefmt;
use crate::workspace::{CleanReport, State, Status};
use crate::{Result as R, guard};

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
        } => {
            let repo = Repo::open(&start)?;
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
        Command::Compare { id } => {
            let run = crate::race::load(&Repo::open(&start)?, id.as_deref())?;
            if cli.json {
                print_json(&run, cli.json_envelope)?
            } else {
                run.display()
            }
            Ok(0)
        }
        Command::Adopt { attempt, branch } => {
            let repo = Repo::open(&start)?;
            let _lock = Lock::acquire(repo.saw_dir())?;
            let name = crate::race::adopt(&repo, attempt, branch.as_deref())?;
            if cli.json {
                print_json(&serde_json::json!({"branch":name}), cli.json_envelope)?
            } else {
                println!("Created branch {name} (not checked out)")
            }
            Ok(0)
        }
        Command::Doctor { fix } => doctor_cmd(cli, &start, *fix),
        Command::Init => {
            let repo = Repo::open(&start)?;
            repo.ensure_saw_dir()?;
            if cli.json {
                print_json(
                    &serde_json::json!({"schema_version":1,"state_dir":repo.saw_dir()}),
                    cli.json_envelope,
                )?;
            } else {
                println!("Initialized saw-my-agent in {}", repo.saw_dir().display());
            }
            Ok(0)
        }
        Command::Snapshot { message } => {
            let repo = Repo::open(&start)?;
            let _lock = Lock::acquire(repo.saw_dir())?;
            let t = Instant::now();
            let c = snapshot::create(&repo, message.as_deref())?;
            if cli.json {
                print_json(&c, cli.json_envelope)?;
            } else {
                println!(
                    "snap {}  {} files ({} added, {} modified, {} deleted vs HEAD)  {:.1}s",
                    short(&c.snapshot.id),
                    c.files,
                    c.vs_head.added,
                    c.vs_head.modified,
                    c.vs_head.deleted,
                    t.elapsed().as_secs_f32()
                );
            }
            Ok(0)
        }
        Command::Log { limit, runs } => {
            let repo = Repo::open(&start)?;
            if *runs {
                let mut all = crate::race::list(&repo)?;
                all.truncate(*limit);
                if cli.json {
                    print_json(&all, cli.json_envelope)?;
                } else if all.is_empty() {
                    println!("no runs yet (try: saw-my-agent race)");
                } else {
                    for r in &all {
                        let when = r
                            .created_at_ms
                            .map_or("unknown".into(), |ms| timefmt::utc(ms / 1000));
                        if r.readable {
                            println!(
                                "{}  {}  {} attempt(s)  base {}  {}",
                                r.id,
                                when,
                                r.attempts,
                                short(&r.base),
                                if r.failed {
                                    "has failures"
                                } else {
                                    "all completed"
                                }
                            );
                        } else {
                            println!(
                                "{}  {}  UNREADABLE (corrupt or unknown run record)",
                                r.id, when
                            );
                        }
                    }
                }
                return Ok(0);
            }
            let mut all = snapshot::list(&repo)?;
            all.truncate(*limit);
            if cli.json {
                print_json(&all, cli.json_envelope)?;
            } else if all.is_empty() {
                println!("no snapshots yet (try: saw-my-agent snapshot)");
            } else {
                for s in &all {
                    println!(
                        "{}  {}  {}",
                        short(&s.id),
                        timefmt::utc(s.created),
                        s.message
                    );
                }
            }
            Ok(0)
        }
        Command::Show { id } => {
            let repo = Repo::open(&start)?;
            let s = snapshot::resolve(&repo, id)?;
            let base = match repo.git().head_tree()? {
                Some(t) => t,
                None => repo.git().empty_tree()?,
            };
            let changes = diff::diff_trees(repo.git(), &base, &s.tree)?;
            if cli.json {
                print_json(
                    &serde_json::json!({ "snapshot": s, "vs_head": changes }),
                    cli.json_envelope,
                )?;
            } else {
                println!("snapshot {}", s.id);
                println!("tree     {}", s.tree);
                println!("created  {}", timefmt::utc(s.created));
                println!("message  {}", s.message);
                println!("vs current HEAD: {} changed file(s)", changes.len());
                print_changes(&changes);
            }
            Ok(0)
        }
        Command::Diff { a, b } => {
            let repo = Repo::open(&start)?;
            let from = snapshot::resolve(&repo, a)?;
            let to_tree = match b {
                Some(id) => snapshot::resolve(&repo, id)?.tree,
                None => {
                    let _lock = Lock::acquire(repo.saw_dir())?;
                    snapshot::capture_tree(&repo)?
                }
            };
            let changes = diff::diff_trees(repo.git(), &from.tree, &to_tree)?;
            if cli.json {
                print_json(&changes, cli.json_envelope)?;
            } else if changes.is_empty() {
                println!("no differences");
            } else {
                print_changes(&changes);
            }
            Ok(0)
        }
        Command::Recover { apply } => {
            let repo = Repo::open(&start)?;
            let _lock = Lock::acquire(repo.saw_dir())?;
            let rollback = restore::recover(&repo, *apply)?;
            if cli.json {
                print_json(&rollback, cli.json_envelope)?
            } else if *apply {
                println!("Recovery verified: {} file(s)", rollback.actions.len())
            } else {
                println!("Recovery preview (no files changed). Run recover --apply after review.");
                for action in rollback.actions {
                    println!("{}", serde_json::to_string(&action)?);
                }
            }
            Ok(0)
        }
        Command::Restore {
            expected_tree,
            id,
            apply,
            delete_new,
        } => {
            let repo = Repo::open(&start)?;
            let _lock = Lock::acquire(repo.saw_dir())?;
            let target = snapshot::resolve(&repo, id)?;
            if *apply && *delete_new && id != &target.id {
                return Err(Error::Usage("Deletion requires the full snapshot ID from the preview, not latest or a prefix".into()));
            }
            let plan = restore::plan(&repo, &target)?;
            if !*apply {
                if cli.json {
                    print_json(&plan, cli.json_envelope)?;
                } else {
                    print_plan(&plan, &target.id);
                }
                return Ok(0);
            }
            if *delete_new && expected_tree.as_deref() != Some(plan.current_tree.as_str()) {
                return Err(Error::Usage("Deletion requires --expected-tree <current_tree> from a matching restore preview".into()));
            }
            let report = restore::apply(&repo, &plan, *delete_new)?;
            if cli.json {
                print_json(&report, cli.json_envelope)?;
            } else {
                println!(
                    "restored {}: {} written, {} deleted (safety snapshot {})",
                    short(&target.id),
                    report.written,
                    report.deleted,
                    short(&report.safety_snapshot)
                );
                for p in &report.kept_new_files {
                    println!("  kept (absent from snapshot): {p}   (use --delete-new to remove)");
                }
                for p in &report.skipped {
                    println!("  skipped: {p}");
                }
                if report.verified {
                    println!("verified: working tree matches the snapshot");
                } else {
                    println!(
                        "note: working tree differs from the snapshot (kept or skipped files)"
                    );
                }
            }
            Ok(0)
        }
        Command::Clean {
            older_than,
            apply,
            runs,
        } => {
            let repo = Repo::open(&start)?;
            let _lock = Lock::acquire(repo.saw_dir())?;
            let min_age = older_than
                .as_deref()
                .map(crate::workspace::parse_age)
                .transpose()?
                .unwrap_or_default();
            let failed = if *runs {
                let report = crate::race::clean(&repo, min_age, *apply)?;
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
                let report = crate::workspace::clean(&repo, min_age, *apply)?;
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
        Command::Guard { command, timeout } => {
            let repo = Repo::open(&start)?;
            let _lock = Lock::acquire(repo.saw_dir())?;
            let report = guard::execute(
                &repo,
                &start,
                command,
                timeout.map(std::time::Duration::from_secs),
                cli.json,
            )?;
            if cli.json {
                print_json(&report, cli.json_envelope)?;
            } else {
                let c = diff::counts(&report.changes);
                eprintln!();
                eprintln!(
                    "guard: before snap {}  after snap {}",
                    short(&report.before.id),
                    short(&report.after.id)
                );
                eprintln!(
                    "changed: {} modified, {} created, {} deleted (command exit {})",
                    c.modified, c.added, c.deleted, report.exit_code
                );
                for ch in &report.changes {
                    eprintln!("  {}  {}", ch.letter(), ch.path);
                }
                if !report.changes.is_empty() {
                    eprintln!(
                        "preview undo: saw-my-agent restore {}",
                        short(&report.before.id)
                    );
                }
            }
            Ok(report.exit_code)
        }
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
        for c in &checks {
            let tag = match c.level {
                Level::Ok => "ok",
                Level::Note => "note",
                Level::Warn => "warn",
                Level::Fail => "FAIL",
            };
            println!("{:<14} {:<5} {}", c.name, tag, c.detail);
        }
    }
    Ok(if checks.iter().any(|c| c.level == Level::Fail) {
        2
    } else {
        0
    })
}

fn print_changes(changes: &[Change]) {
    for c in changes {
        println!("  {}  {}", c.letter(), c.path);
    }
}

fn print_plan(plan: &restore::Plan, id: &str) {
    println!(
        "Current tree: {} (required as --expected-tree for --delete-new)",
        plan.current_tree
    );
    if plan.actions.is_empty() {
        println!("working tree already matches snapshot {id}");
        return;
    }
    println!("restore plan for snapshot {id} (dry run; pass --apply to execute)");
    for a in &plan.actions {
        match a {
            Action::Create { path, .. } => println!("  create     {path}"),
            Action::Overwrite { path, .. } => println!("  overwrite  {path}"),
            Action::Delete { path } => {
                println!(
                    "  delete     {path}   (only with --delete-new and --expected-tree; absent from snapshot)"
                )
            }
            Action::Skip { path, reason } => println!("  skip       {path}   ({reason})"),
        }
    }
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
