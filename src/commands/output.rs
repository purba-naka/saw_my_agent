//! Text helpers shared by several commands.

use std::path::{Path, PathBuf};

use crate::diff::Change;
use crate::error::Result;
use crate::restore::{self, Action};
use crate::store::Repo;
use crate::style::{self, Stream};

/// Patches show file contents, which may contain terminal control sequences;
/// escape them and cap the size like other external text.
pub(super) fn patch_text(repo: &Repo, a: &str, b: &str) -> Result<String> {
    const MAX_PATCH_BYTES: usize = 1024 * 1024;
    let raw = repo.git().diff_patch(a, b)?;
    Ok(crate::error::sanitize_diagnostic(&raw, MAX_PATCH_BYTES))
}

pub(super) fn change_line(changes: &[Change], on: bool) -> String {
    changes
        .iter()
        .map(|c| {
            let letter = c.letter();
            let tag = style::paint(on, style::change_color(letter), &letter.to_string());
            format!("  {tag}  {}\n", c.path)
        })
        .collect()
}

pub(super) fn print_changes(changes: &[Change]) {
    print!("{}", change_line(changes, style::on(Stream::Out)));
}

/// `given` are the paths as typed, for the commands that follow the preview.
pub(super) fn print_plan(plan: &restore::Plan, id: &str, repo: Option<&Path>, given: &[PathBuf]) {
    println!(
        "Current tree: {} (required as --expected-tree for --delete-new)",
        plan.current_tree
    );
    if plan.actions.is_empty() {
        println!("working tree already matches snapshot {id}");
        return;
    }
    let scope = match plan.paths.is_empty() {
        true => String::new(),
        false => format!(", only {}", plan.paths.join(", ")),
    };
    println!("restore plan for snapshot {id}{scope} (dry run; pass --apply to execute)");
    let mut deletes = false;
    for a in &plan.actions {
        match a {
            Action::Create { path, .. } => println!("  create     {path}"),
            Action::Overwrite { path, .. } => println!("  overwrite  {path}"),
            Action::Delete { path } => {
                deletes = true;
                println!(
                    "  delete     {path}   (only with --delete-new and --expected-tree; absent from snapshot)"
                )
            }
            Action::Skip { path, reason } => println!("  skip       {path}   ({reason})"),
        }
    }
    let Some(command) = command(repo, id, given) else {
        println!(
            "to apply: run the same command with --apply (a path has characters that shells read differently)"
        );
        return;
    };
    println!("to apply:            {command} --apply");
    if deletes {
        println!(
            "to also delete new:  {command} --apply --delete-new --expected-tree {}",
            plan.current_tree
        );
    }
}

/// The previewed command, or `None` when no spelling is safe to paste in both
/// bash and PowerShell.
fn command(repo: Option<&Path>, id: &str, given: &[PathBuf]) -> Option<String> {
    let mut command = "saw-my-agent ".to_owned();
    if let Some(repo) = repo {
        command.push_str(&format!("--repo {} ", quoted(repo)?));
    }
    command.push_str(&format!("restore {id}"));
    for path in given {
        command.push_str(&format!(" {}", quoted(path)?));
    }
    Some(command)
}

fn quoted(path: &Path) -> Option<String> {
    let mut text = path.to_str()?.to_owned();
    if cfg!(windows) {
        // Both shells take `/`; bash would drop a `\`.
        text = text.replace('\\', "/");
    }
    // The shells escape a quote in different ways, PowerShell also takes
    // typographic ones for quotes, and a dash would start an option.
    // `//?/` is `\\?\`, which only works with backslashes.
    let ambiguous = |c: char| c.is_control() || matches!(c, '\'' | '\u{2018}'..='\u{201b}');
    if text.is_empty()
        || text.starts_with(['-', '~'])
        || text.starts_with("//?/")
        || text.contains(ambiguous)
    {
        return None;
    }
    let plain = |c: char| c.is_alphanumeric() || "/._-:".contains(c);
    // Nothing is expanded in single quotes.
    Some(match text.chars().all(plain) {
        true => text,
        false => format!("'{text}'"),
    })
}
