//! Files that deserve a look. Observations only; nothing is blocked.

use super::files::{FileIndex, FileUse, Place};
use super::{Observation, ObservationKind, one_line};
use crate::activity::{Session, Source};
use crate::snapshot::sensitive;

const MANIFESTS: [&str; 10] = [
    "Cargo.toml",
    "Cargo.lock",
    "package.json",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "requirements.txt",
    "pyproject.toml",
    "go.mod",
    "go.sum",
];

/// Changed files that no recorded call edited. Only checked when every edit
/// call would have been seen; otherwise a note says it was not.
pub(super) fn changed_without_edit(
    session: &Session,
    index: &FileIndex,
    linked_worktrees: bool,
    notes: &mut Vec<String>,
) -> Option<Observation> {
    if index.files().all(|f| f.changed.is_none()) {
        return None;
    }
    let reason = if session.source != Source::Hook {
        Some("only hook sessions are checked")
    } else if session.entries.is_empty() {
        Some("no calls were recorded")
    } else if index.without_path > 0 {
        Some("some file-tool calls have no recorded path")
    } else if session.unreadable_lines > 0 {
        Some("some log lines could not be read")
    } else if session.log_full {
        Some("the log reached its size limit")
    } else if session.shared_guard {
        Some("another session ran under the same guard")
    } else if linked_worktrees && index.unplaced {
        Some("some calls may belong to another worktree")
    } else {
        None
    };
    if let Some(reason) = reason {
        notes.push(format!(
            "Changes without a recorded Edit/Write call could not be checked: {reason}."
        ));
        return None;
    }
    let paths: Vec<String> = index
        .files()
        .filter(|f| f.changed.is_some() && f.edit_calls.is_empty())
        .map(|f| f.path.clone())
        .collect();
    (!paths.is_empty()).then(|| Observation {
        kind: ObservationKind::ChangedWithoutEdit,
        text: format!(
            "{} changed file(s) have no recorded Edit/Write call; the changes may come from \
             shell commands, the user, or other tools",
            paths.len()
        ),
        calls: Vec::new(),
        paths,
    })
}

pub(super) fn sensitive_files(index: &FileIndex) -> Vec<Observation> {
    index
        .files()
        .filter(|f| sensitive(&f.path) && !is_template(&f.path))
        .map(|f| {
            let mut facts = Vec::new();
            if !f.read_calls.is_empty() {
                facts.push(format!("{} read call(s)", f.read_calls.len()));
            }
            if !f.edit_calls.is_empty() {
                facts.push(format!("{} edit call(s)", f.edit_calls.len()));
            }
            if let Some(letter) = f.changed {
                facts.push(format!("changed ({letter})"));
            }
            let what = format!("Sensitive file name, {}", facts.join(", "));
            about(ObservationKind::Sensitive, &what, f)
        })
        .collect()
}

/// For hook sessions, whose call paths point into the real checkout.
pub(super) fn outside_checkout(index: &FileIndex) -> Vec<Observation> {
    calls_outside(index, Place::Outside, "outside its checkout")
}

/// For race attempts, which should only work in their own worktree.
pub(super) fn outside_worktree(index: &FileIndex) -> Vec<Observation> {
    calls_outside(
        index,
        Place::RealCheckout,
        "in this checkout, not in the attempt's worktree",
    )
}

fn calls_outside(index: &FileIndex, place: Place, wording: &str) -> Vec<Observation> {
    index
        .files()
        .filter(|f| f.place == place && !f.calls().is_empty())
        .map(|f| {
            let what = format!("{} file-tool call(s) {wording}", f.calls().len());
            about(ObservationKind::OutsideCheckout, &what, f)
        })
        .collect()
}

pub(super) fn manifests(index: &FileIndex) -> Vec<Observation> {
    index
        .files()
        .filter(|f| f.changed.is_some() && is_manifest(&f.path))
        .map(|f| {
            let what = "Dependency or CI file changed";
            about(ObservationKind::ManifestChanged, what, f)
        })
        .collect()
}

/// `.env.example` and the like are committed placeholders.
fn is_template(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    [".example", ".sample", ".template"]
        .iter()
        .any(|end| path.ends_with(end))
}

fn is_manifest(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    MANIFESTS.contains(&name) || path.starts_with(".github/workflows/")
}

/// An observation about one file, resting on every call that named it.
fn about(kind: ObservationKind, what: &str, file: &FileUse) -> Observation {
    Observation {
        kind,
        text: format!("{what}: {}", one_line(&file.path)),
        calls: file.calls(),
        paths: vec![file.path.clone()],
    }
}
