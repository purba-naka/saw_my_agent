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
use crate::style::{self, Cell, Stream};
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
            all.truncate(*limit);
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
        Command::Show { id: None, patch } => {
            let repo = Repo::open(&start)?;
            show_last_session(cli, &repo, *patch)
        }
        Command::Show {
            id: Some(id),
            patch,
        } => {
            let repo = Repo::open(&start)?;
            let s = snapshot::resolve(&repo, id)?;
            let base = match repo.git().head_tree()? {
                Some(t) => t,
                None => repo.git().empty_tree()?,
            };
            let changes = diff::diff_trees(repo.git(), &base, &s.tree)?;
            let text = if *patch {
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
        Command::Hook {
            global,
            install,
            uninstall,
            apply,
            print_config,
            status,
        } => {
            if *apply && !(*uninstall || *global && *install) {
                return Err(crate::error::Error::Usage(
                    "--apply requires --uninstall or --install --global".into(),
                ));
            }
            if *status {
                let report = crate::activity::hook_status(&start);
                if cli.json {
                    print_json(&report, cli.json_envelope)?;
                } else {
                    println!("Claude hook configuration (not a runtime check)");
                    println!("Local:  {}", report.local);
                    println!("Global: {}", report.global);
                }
                return Ok(i32::from(
                    report.local == "invalid" || report.global == "invalid",
                ));
            }
            if *print_config {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&crate::activity::hook_config(*global))?
                );
            } else if *install || *uninstall {
                let scope = if *global { "global" } else { "local" };
                let report = if *global {
                    crate::activity::change_global_hook(*uninstall, *apply)?
                } else {
                    let repo = Repo::open(&start)?;
                    crate::activity::change_hook(&repo, *uninstall, *install || *apply)?
                };
                if cli.json {
                    print_json(&report, cli.json_envelope)?;
                } else if report.changed == 0 {
                    println!(
                        "{}",
                        if *install {
                            "Hook already installed."
                        } else {
                            "No matching hook to remove."
                        }
                    );
                } else if !report.applied {
                    println!(
                        "Preview: {} {} {scope} hook(s). Repeat with --apply to confirm.",
                        if *install {
                            "install metadata-only"
                        } else {
                            "remove"
                        },
                        report.changed
                    );
                } else {
                    println!(
                        "{} {} {scope} hook(s).",
                        if *install { "Installed" } else { "Removed" },
                        report.changed
                    );
                    if let Some(path) = report.backup {
                        println!(
                            "Backup: {}",
                            crate::error::sanitize_diagnostic(&path.display().to_string(), 4096)
                        );
                    }
                }
            } else {
                // Called by Claude Code after every tool call: stay silent and never
                // block or fail the agent. Keep at most 8 MiB, but read to the end:
                // closing stdin early would hand the writing agent a broken pipe.
                use std::io::Read;
                let mut payload = Vec::new();
                let mut stdin = std::io::stdin().lock();
                let _ = (&mut stdin).take(8 * 1024 * 1024).read_to_end(&mut payload);
                let _ = std::io::copy(&mut stdin, &mut std::io::sink());
                let _ = crate::activity::record_scoped_hook(&payload, &start, *global);
            }
            Ok(0)
        }
        Command::Activity {
            session,
            text,
            expand,
            changes,
            storage,
            prune_days,
            apply,
            expected,
            recover_prune,
        } => {
            let repo = Repo::open(&start)?;
            if *storage || prune_days.is_some() || *recover_prune {
                let report = crate::retention::run(
                    &repo,
                    *prune_days,
                    *apply,
                    *recover_prune,
                    expected.as_deref(),
                )?;
                print_json(&report, cli.json_envelope)?;
                return Ok(0);
            }
            let reload = || crate::activity::discover_matching(&repo, session.as_deref());
            let sessions = reload()?;
            let interactive = !cli.json
                && !*text
                && style::on(Stream::Out)
                && std::io::IsTerminal::is_terminal(&std::io::stdin());
            // Change sets cost Git calls, so they are only computed on
            // request, one session at a time. The cache diffs a guard shared
            // by several (resumed) sessions once.
            let mut change_cache = std::collections::HashMap::new();
            let snapshots = if *changes && !interactive {
                snapshot::list(&repo)?
            } else {
                Vec::new()
            };
            if cli.json && *changes {
                #[derive(serde::Serialize)]
                struct WithChanges<'a> {
                    #[serde(flatten)]
                    session: &'a crate::activity::Session,
                    changes: Vec<crate::changes::ChangeSet>,
                }
                let mut out: Vec<WithChanges> = Vec::with_capacity(sessions.len());
                for session in &sessions {
                    let changes = crate::changes::for_session_cached(
                        &repo,
                        session,
                        &snapshots,
                        &mut change_cache,
                    );
                    out.push(WithChanges { session, changes });
                }
                print_json(&out, cli.json_envelope)?;
            } else if cli.json {
                print_json(&sessions, cli.json_envelope)?;
            } else if interactive {
                crate::tui::run(sessions, &repo, reload)?;
            } else if sessions.is_empty() {
                println!(
                    "No recorded activity yet.\nInteractive Claude Code sessions: saw-my-agent hook --install\nRaces record it automatically."
                );
            } else if *changes {
                let colour = style::on(Stream::Out);
                for session in &sessions {
                    print!(
                        "{}",
                        crate::activity::render_text(
                            std::slice::from_ref(session),
                            *expand,
                            colour
                        )
                    );
                    let sets = crate::changes::for_session_cached(
                        &repo,
                        session,
                        &snapshots,
                        &mut change_cache,
                    );
                    print!(
                        "{}",
                        crate::changes::render_text(&repo, &sets, *expand, colour)
                    );
                }
            } else {
                print!(
                    "{}",
                    crate::activity::render_text(&sessions, *expand, style::on(Stream::Out))
                );
            }
            Ok(0)
        }
        Command::Guard { command, timeout } => {
            let repo = Repo::open(&start)?;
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

/// Patches show file contents, which may contain terminal control sequences;
/// escape them and cap the size like other external text.
fn patch_text(repo: &Repo, a: &str, b: &str) -> Result<String> {
    const MAX_PATCH_BYTES: usize = 1024 * 1024;
    let raw = repo.git().diff_patch(a, b)?;
    Ok(crate::error::sanitize_diagnostic(&raw, MAX_PATCH_BYTES))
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

fn change_line(changes: &[Change], on: bool) -> String {
    changes
        .iter()
        .map(|c| {
            let letter = c.letter();
            let tag = style::paint(on, style::change_color(letter), &letter.to_string());
            format!("  {tag}  {}\n", c.path)
        })
        .collect()
}

fn print_changes(changes: &[Change]) {
    print!("{}", change_line(changes, style::on(Stream::Out)));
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
