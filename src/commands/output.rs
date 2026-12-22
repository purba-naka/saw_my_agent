//! Text helpers shared by several commands.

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

pub(super) fn print_plan(plan: &restore::Plan, id: &str) {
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
