//! Which files a session changed, from the snapshots that bracket it.
//!
//! Read-only: this module never creates snapshots or touches the working
//! tree. A guard's changes cover the whole working tree during the guarded
//! command (edits by the user included); a race attempt's cover its own
//! worktree.

use std::collections::HashMap;

use serde::Serialize;

use crate::activity::{Session, Source};
use crate::diff::{self, Change};
use crate::error::sanitize_diagnostic;
use crate::snapshot::{Snapshot, short};
use crate::store::Repo;

mod patch;
pub use patch::{file_patch, patch_line_color};

/// Note on a guard whose command is still running; its changes will appear.
pub const STILL_RUNNING: &str = "Guard still running: changes appear when it finishes.";

/// File changes for one guard or race attempt. `changes` is `None` when they
/// are not known; `note` says why.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChangeSet {
    /// `guard <id>`, `race <run>/<n>`, or `none`.
    pub origin: String,
    /// Tree before and after; both present when `changes` is known.
    pub from: Option<String>,
    pub to: Option<String>,
    /// Guard's before snapshot, the recovery point for `restore`.
    pub before: Option<String>,
    pub changes: Option<Vec<Change>>,
    pub note: Option<String>,
}

impl ChangeSet {
    fn unknown(origin: &str, before: Option<String>, note: String) -> ChangeSet {
        ChangeSet {
            origin: origin.to_owned(),
            from: None,
            to: None,
            before,
            changes: None,
            note: Some(note),
        }
    }
}

/// Guards a hook session ran under, in order of first appearance. A resumed
/// Claude session can span several guards.
pub fn guard_ids(session: &Session) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let marks = session.lifecycle.iter().map(|m| (m.ts_ms, &m.guard_id));
    let calls = session.entries.iter().map(|e| (e.ts_ms, &e.guard_id));
    let mut all: Vec<_> = marks.chain(calls).collect();
    all.sort_by_key(|(ts, _)| *ts);
    for (_, id) in all {
        if let Some(id) = id
            && !ids.contains(id)
        {
            ids.push(id.clone());
        }
    }
    ids
}

/// Change sets for a session. Never fails: each problem becomes a note.
/// `snapshots` is `snapshot::list(repo)`, passed in so callers list once.
pub fn for_session(repo: &Repo, session: &Session, snapshots: &[Snapshot]) -> Vec<ChangeSet> {
    for_session_cached(repo, session, snapshots, &mut HashMap::new())
}

/// Like `for_session`, reusing sets already computed in `cache` (keyed by
/// origin) so a guard shared by several sessions is diffed once per
/// invocation. Only for one-shot callers: entries never expire.
pub fn for_session_cached(
    repo: &Repo,
    session: &Session,
    snapshots: &[Snapshot],
    cache: &mut HashMap<String, ChangeSet>,
) -> Vec<ChangeSet> {
    match session.source {
        Source::Race => {
            let target = session.label.strip_prefix("race ").unwrap_or_default();
            vec![cached(cache, format!("race {target}"), || {
                for_race(repo, target)
            })]
        }
        Source::Guard => {
            let id = session.label.strip_prefix("guard ").unwrap_or_default();
            vec![cached(cache, format!("guard {id}"), || {
                for_guard(repo, id, snapshots)
            })]
        }
        Source::Hook => {
            let ids = guard_ids(session);
            if ids.is_empty() {
                return vec![ChangeSet::unknown(
                    "none",
                    None,
                    "Not recorded: this session did not run under `saw-my-agent guard`.".into(),
                )];
            }
            ids.iter()
                .map(|id| {
                    cached(cache, format!("guard {id}"), || {
                        for_guard(repo, id, snapshots)
                    })
                })
                .collect()
        }
    }
}

fn cached(
    cache: &mut HashMap<String, ChangeSet>,
    origin: String,
    compute: impl FnOnce() -> ChangeSet,
) -> ChangeSet {
    cache.entry(origin).or_insert_with(compute).clone()
}

/// Finds a snapshot in the caller's list, then in a fresh listing taken at
/// most once: the caller's list may predate a guard that started or
/// finished since.
fn find_snapshot(
    repo: &Repo,
    listed: &[Snapshot],
    fresh: &mut Option<Vec<Snapshot>>,
    id: &str,
) -> Option<Snapshot> {
    if let Some(s) = listed.iter().find(|s| s.id == id) {
        return Some(s.clone());
    }
    let fresh = fresh.get_or_insert_with(|| crate::snapshot::list(repo).unwrap_or_default());
    fresh.iter().find(|s| s.id == id).cloned()
}

fn for_guard(repo: &Repo, id: &str, snapshots: &[Snapshot]) -> ChangeSet {
    let origin = format!("guard {id}");
    let Some((record, running)) = crate::guard::guard_status(repo, id) else {
        return ChangeSet::unknown(&origin, None, "Guard record missing or unreadable.".into());
    };
    let mut fresh = None;
    let Some(before) = find_snapshot(repo, snapshots, &mut fresh, &record.before) else {
        return ChangeSet::unknown(&origin, None, "Before snapshot not found.".into());
    };
    // The manifest is only a pointer: the snapshots themselves must say they
    // are this guard's before/after pair, as `guard::last_session` requires.
    if !crate::guard::is_guard_before(&before) {
        return ChangeSet::unknown(
            &origin,
            None,
            "Guard record does not point at a guard before snapshot; not trusted.".into(),
        );
    }
    let recovery = Some(before.id.clone());
    let Some(after_id) = &record.after else {
        if running {
            return ChangeSet::unknown(&origin, recovery, STILL_RUNNING.into());
        }
        return ChangeSet::unknown(
            &origin,
            recovery,
            format!(
                "Guard did not finish. Compare with: saw-my-agent diff {}",
                short(&before.id)
            ),
        );
    };
    let Some(after) = find_snapshot(repo, snapshots, &mut fresh, after_id) else {
        return ChangeSet::unknown(&origin, recovery, "After snapshot not found.".into());
    };
    if !crate::guard::is_guard_pair(&before, &after) {
        return ChangeSet::unknown(
            &origin,
            recovery,
            "Guard record does not match its snapshots (the after snapshot does not name this \
             before snapshot); not trusted."
                .into(),
        );
    }
    known(repo, origin, &before.tree, &after.tree, recovery)
}

fn for_race(repo: &Repo, target: &str) -> ChangeSet {
    let origin = format!("race {target}");
    // Canonical numbers only: `01` would name the same attempt as `1`.
    let parsed = target.split_once('/').and_then(|(id, raw)| {
        let n = raw.parse::<usize>().ok()?;
        (n.to_string() == raw).then_some((id, n))
    });
    let Some((id, n)) = parsed else {
        return ChangeSet::unknown(&origin, None, "Invalid race attempt label.".into());
    };
    match crate::race::attempt_trees(repo, id, n) {
        Ok((from, to)) => known(repo, origin, &from, &to, None),
        Err(e) => ChangeSet::unknown(&origin, None, sanitize_diagnostic(&e.to_string(), 400)),
    }
}

fn known(repo: &Repo, origin: String, from: &str, to: &str, before: Option<String>) -> ChangeSet {
    match diff::diff_trees(repo.git(), from, to) {
        Ok(changes) => ChangeSet {
            origin,
            from: Some(from.to_owned()),
            to: Some(to.to_owned()),
            before,
            changes: Some(changes),
            note: None,
        },
        Err(e) => ChangeSet::unknown(&origin, before, sanitize_diagnostic(&e.to_string(), 400)),
    }
}

/// Plain or coloured outline of change sets for `activity --text --changes`.
/// `patches` adds each file's patch, computed one file at a time.
pub fn render_text(repo: &Repo, sets: &[ChangeSet], patches: bool, colour: bool) -> String {
    use crate::style::{self, paint};
    let mut out = String::new();
    for set in sets {
        let origin = sanitize_diagnostic(&set.origin, 200);
        let Some(changes) = &set.changes else {
            let note = set.note.as_deref().unwrap_or("Changes not known.");
            out.push_str(&format!("  Changes ({origin}): {note}\n"));
            continue;
        };
        let c = diff::counts(changes);
        out.push_str(&format!(
            "  {} ({origin}): {} file(s), {} added, {} modified, {} deleted\n",
            paint(colour, style::BOLD, "Changes"),
            changes.len(),
            c.added,
            c.modified,
            c.deleted
        ));
        if set.origin.starts_with("guard ") {
            out.push_str(&paint(
                colour,
                style::DIM,
                "    Whole working tree during the guarded command, not only the agent's edits.",
            ));
            out.push('\n');
        }
        for change in changes {
            let letter = change.letter();
            out.push_str(&format!(
                "    {}  {}\n",
                paint(colour, style::change_color(letter), &letter.to_string()),
                sanitize_diagnostic(&change.path, 4096)
            ));
            if !patches {
                continue;
            }
            let text = file_patch(repo, set, change)
                .unwrap_or_else(|e| sanitize_diagnostic(&e.to_string(), 400));
            for line in text.lines() {
                let shown = match patch_line_color(line) {
                    Some(color) => paint(colour, color, line),
                    None => line.to_owned(),
                };
                out.push_str(&format!("        {shown}\n"));
            }
        }
        if let Some(before) = set.before.as_deref().filter(|_| !changes.is_empty()) {
            out.push_str(&format!(
                "    Undo (preview first): saw-my-agent restore {}\n",
                short(before)
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests;
