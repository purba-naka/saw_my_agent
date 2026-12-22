//! `init`, `snapshot`, `log`, `show <id>`, `diff`, `recover` and `restore`.

use std::path::Path;
use std::time::Instant;

use super::output::{patch_text, print_changes, print_plan};
use super::print_json;
use crate::cli::Cli;
use crate::diff;
use crate::error::{Error, Result};
use crate::lock::Lock;
use crate::restore;
use crate::snapshot::{self, short};
use crate::store::Repo;
use crate::style::{self, Cell, Stream};
use crate::timefmt;

pub(super) fn init(cli: &Cli, start: &Path) -> Result<i32> {
    let repo = Repo::open(start)?;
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

pub(super) fn snapshot(cli: &Cli, start: &Path, message: &Option<String>) -> Result<i32> {
    let repo = Repo::open(start)?;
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

pub(super) fn log(cli: &Cli, start: &Path, limit: usize, runs: bool) -> Result<i32> {
    let repo = Repo::open(start)?;
    if runs {
        let mut all = crate::race::list(&repo)?;
        all.truncate(limit);
        if cli.json {
            print_json(&all, cli.json_envelope)?;
        } else if all.is_empty() {
            println!("no runs yet (try: saw-my-agent race)");
        } else if style::on(Stream::Out) {
            let rows: Vec<Vec<Cell>> = all
                .iter()
                .map(|r| {
                    let when = r
                        .created_at_ms
                        .map_or("unknown".into(), |ms| timefmt::utc(ms / 1000));
                    let (state, color) = if !r.readable {
                        ("UNREADABLE", style::RED)
                    } else if r.failed {
                        ("has failures", style::YELLOW)
                    } else {
                        ("all completed", style::GREEN)
                    };
                    vec![
                        Cell::plain(&r.id),
                        Cell::plain(when),
                        Cell::plain(if r.readable {
                            r.attempts.to_string()
                        } else {
                            "-".into()
                        }),
                        Cell::plain(if r.readable {
                            short(&r.base).to_string()
                        } else {
                            "-".into()
                        }),
                        Cell::colored(state, color),
                    ]
                })
                .collect();
            print!(
                "{}",
                style::table(
                    true,
                    &["RUN", "WHEN (UTC)", "ATTEMPTS", "BASE", "STATE"],
                    &rows
                )
            );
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
    all.truncate(limit);
    if cli.json {
        print_json(&all, cli.json_envelope)?;
    } else if all.is_empty() {
        println!("no snapshots yet (try: saw-my-agent snapshot)");
    } else if style::on(Stream::Out) {
        let rows: Vec<Vec<Cell>> = all
            .iter()
            .map(|s| {
                vec![
                    Cell::colored(short(&s.id), style::YELLOW),
                    Cell::plain(timefmt::utc(s.created)),
                    Cell::plain(s.message.trim_start_matches("saw snapshot: ")),
                ]
            })
            .collect();
        print!(
            "{}",
            style::table(true, &["ID", "WHEN (UTC)", "MESSAGE"], &rows)
        );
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

pub(super) fn show(cli: &Cli, start: &Path, id: &str, patch: bool) -> Result<i32> {
    let repo = Repo::open(start)?;
    let s = snapshot::resolve(&repo, id)?;
    let base = match repo.git().head_tree()? {
        Some(t) => t,
        None => repo.git().empty_tree()?,
    };
    let changes = diff::diff_trees(repo.git(), &base, &s.tree)?;
    let text = if patch {
        Some(patch_text(&repo, &base, &s.tree)?)
    } else {
        None
    };
    if cli.json {
        print_json(
            &serde_json::json!({ "snapshot": s, "vs_head": changes, "patch": text }),
            cli.json_envelope,
        )?;
    } else {
        println!("snapshot {}", s.id);
        println!("tree     {}", s.tree);
        println!("created  {}", timefmt::utc(s.created));
        println!("message  {}", s.message);
        println!("vs current HEAD: {} changed file(s)", changes.len());
        print_changes(&changes);
        if let Some(t) = text {
            println!();
            print!("{t}");
        }
    }
    Ok(0)
}

pub(super) fn diff(cli: &Cli, start: &Path, a: &str, b: &Option<String>) -> Result<i32> {
    let repo = Repo::open(start)?;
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

pub(super) fn recover(cli: &Cli, start: &Path, apply: bool) -> Result<i32> {
    let repo = Repo::open(start)?;
    let _lock = Lock::acquire(repo.saw_dir())?;
    let rollback = restore::recover(&repo, apply)?;
    if cli.json {
        print_json(&rollback, cli.json_envelope)?
    } else if apply {
        println!("Recovery verified: {} file(s)", rollback.actions.len())
    } else {
        println!("Recovery preview (no files changed). Run recover --apply after review.");
        for action in rollback.actions {
            println!("{}", serde_json::to_string(&action)?);
        }
    }
    Ok(0)
}

pub(super) fn restore(
    cli: &Cli,
    start: &Path,
    expected_tree: &Option<String>,
    id: &str,
    apply: bool,
    delete_new: bool,
) -> Result<i32> {
    let repo = Repo::open(start)?;
    let _lock = Lock::acquire(repo.saw_dir())?;
    let target = snapshot::resolve(&repo, id)?;
    if apply && delete_new && id != target.id {
        return Err(Error::Usage(
            "Deletion requires the full snapshot ID from the preview, not latest or a prefix"
                .into(),
        ));
    }
    let plan = restore::plan(&repo, &target)?;
    if !apply {
        if cli.json {
            print_json(&plan, cli.json_envelope)?;
        } else {
            print_plan(&plan, &target.id);
        }
        return Ok(0);
    }
    if delete_new && expected_tree.as_deref() != Some(plan.current_tree.as_str()) {
        return Err(Error::Usage(
            "Deletion requires --expected-tree <current_tree> from a matching restore preview"
                .into(),
        ));
    }
    let report = restore::apply(&repo, &plan, delete_new)?;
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
            println!("note: working tree differs from the snapshot (kept or skipped files)");
        }
    }
    Ok(0)
}
