//! Evidence-backed observations about one recorded session.
//!
//! Computed from data that is already recorded: no git or model calls, and the
//! only file system access is resolving links in recorded paths. Missing data stays missing (`None` or a note), never zero, and every
//! observation names the calls or files it rests on. Texts state facts, not
//! verdicts.

use std::path::Path;

use serde::Serialize;

use crate::activity::{Session, Source, hidden_calls};
use crate::changes::ChangeSet;
use crate::error::sanitize_diagnostic;

mod files;
mod patterns;
mod review;
mod stats;
mod text;

pub(crate) use text::evidence_line;
pub use text::render_text;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Insights {
    /// `None` when the log was too large to load.
    pub calls: Option<usize>,
    /// Calls whose input was recorded (possibly truncated).
    pub with_input: Option<usize>,
    pub tools: Vec<ToolStat>,
    /// MCP tools added up per server.
    pub servers: Vec<ToolStat>,
    /// Indices into `Session::entries`, longest known duration first.
    pub slowest: Vec<usize>,
    pub files: Vec<FileStat>,
    pub observations: Vec<Observation>,
    /// What could not be checked or is not covered.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolStat {
    pub name: String,
    pub calls: usize,
    /// Failed or interrupted.
    pub failed: usize,
    /// Outcome not recorded.
    pub unknown: usize,
    /// Over the calls with a known duration; `None` when there are none.
    pub total_ms: Option<u64>,
    pub median_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FileStat {
    /// Relative to the checkout when inside it, always with `/`.
    pub path: String,
    /// `Read` calls, whatever their outcome.
    pub reads: usize,
    /// `Write`/`Edit`/`MultiEdit`/`NotebookEdit` calls, whatever their outcome.
    pub edits: usize,
    /// Status letter from a guard or race change set.
    pub changed: Option<char>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Observation {
    pub kind: ObservationKind,
    pub text: String,
    /// Indices into `Session::entries`.
    pub calls: Vec<usize>,
    pub paths: Vec<String>,
}

/// Observations are listed in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationKind {
    Repeated,
    FailureStreak,
    Reread,
    ChangedWithoutEdit,
    Sensitive,
    OutsideCheckout,
}

/// Everything that can be said about `session`. `changes` are its guard or
/// race change sets and `root` is the checkout its paths are relative to.
pub fn analyse(session: &Session, changes: &[ChangeSet], root: &Path) -> Insights {
    let entries = &session.entries;
    let with_input = entries.iter().filter(|e| !e.input.is_null()).count();
    let index = files::index(session, changes, root);
    let mut notes = Vec::new();
    if with_input < entries.len() {
        notes.push(format!(
            "input recorded for {with_input} of {} calls; repeats and files cover only those.",
            entries.len()
        ));
    }
    if session.not_loaded {
        notes.push("The log is over the read limit; its calls were not examined.".into());
    } else if session.unreadable_lines > 0 {
        notes.push(format!(
            "{} log line(s) could not be read; some calls may be missing.",
            session.unreadable_lines
        ));
    }
    if index.without_path > 0 {
        notes.push(format!(
            "{} file-tool call(s) have no recorded path; per-file counts may be low.",
            index.without_path
        ));
    }
    let hidden = entries
        .iter()
        .map(|e| hidden_calls(&e.tool, &e.input))
        .sum::<usize>();
    if hidden > 0 && session.source == Source::Hook {
        notes.push(format!(
            "{hidden} subagent or script call(s) do not report the calls they make; per-file \
             counts may be low."
        ));
    }
    let unknown_sets = changes.iter().filter(|c| c.changes.is_none()).count();
    if unknown_sets > 0 {
        notes.push(format!(
            "File changes are not known for {unknown_sets} of {} change set(s).",
            changes.len()
        ));
    }

    let truncated = entries
        .iter()
        .filter(|e| e.input.get("_truncated").is_some())
        .count();
    if truncated > 0 {
        notes.push(format!(
            "{truncated} call(s) had truncated input and were not compared for repeats."
        ));
    }
    if session.log_full {
        notes.push("The log reached its size limit; later calls are missing.".into());
    }
    let linked_worktrees = has_linked_worktrees(root);
    let unplaced = linked_worktrees && index.unplaced;

    let mut observations = patterns::repeated(entries);
    observations.extend(patterns::failure_streaks(entries));
    observations.extend(patterns::rereads(entries, &index));
    observations.extend(review::changed_without_edit(
        session,
        &index,
        linked_worktrees,
        &mut notes,
    ));
    observations.extend(review::sensitive_files(&index));
    match session.source {
        Source::Hook if unplaced => notes.push(
            "Outside-checkout check not available: some calls may belong to another worktree."
                .into(),
        ),
        Source::Hook => observations.extend(review::outside_checkout(&index)),
        Source::Race => {
            observations.extend(review::outside_worktree(&index));
            notes.push(
                "Outside-checkout check not available for race attempts, except for calls \
                 into this checkout."
                    .into(),
            );
        }
        // A guard-only run has no calls to check.
        Source::Guard => {}
    }
    notes.push("File access by shell commands is not covered.".into());

    Insights {
        calls: (!session.not_loaded).then_some(entries.len()),
        with_input: (!session.not_loaded).then_some(with_input),
        tools: stats::per_tool(entries),
        servers: stats::per_server(entries),
        slowest: stats::slowest(entries),
        files: index.into_stats(),
        observations,
        notes,
    }
}

/// A file that calls edited or a change set names, in one comparable form.
pub(crate) struct TouchedFile {
    pub path: String,
    /// Whatever their outcome.
    pub edit_calls: Vec<usize>,
    /// A change set shows that the content is different.
    pub changed: bool,
}

/// Deleted files are left out: they no longer do anything.
pub(crate) fn touched_files(
    session: &Session,
    changes: &[ChangeSet],
    root: &Path,
) -> Vec<TouchedFile> {
    let index = files::index(session, changes, root);
    let touched = |f: &&files::FileUse| match f.changed {
        Some(letter) => letter != 'D',
        None => !f.edit_calls.is_empty(),
    };
    let files = index.files().filter(touched);
    files
        .map(|f| TouchedFile {
            path: f.path.clone(),
            edit_calls: f.edit_calls.clone(),
            changed: f.changed.is_some(),
        })
        .collect()
}

/// Read from disk, not from git: a linked worktree has a `.git` file, and the
/// main checkout lists its linked ones under `.git/worktrees`.
fn has_linked_worktrees(root: &Path) -> bool {
    let git = root.join(".git");
    git.is_file()
        || std::fs::read_dir(git.join("worktrees")).is_ok_and(|mut dirs| dirs.next().is_some())
}

/// Recorded names and paths are untrusted: escape them and keep them on one line.
pub(crate) fn one_line(text: &str) -> String {
    sanitize_diagnostic(text, 400).replace(['\n', '\t'], " ")
}

#[cfg(test)]
mod tests;
