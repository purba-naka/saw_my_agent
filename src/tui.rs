//! Interactive activity browser: sessions -> calls -> detail lines.
//!
//! `App` holds all state and is pure apart from `draw`; `run` is a thin loop
//! (read event -> `App::handle_key` -> draw) so the logic is testable with
//! `TestBackend` and no real terminal.

mod attention_rows;
mod change_rows;
mod draw;
mod entry_view;
mod input;
mod insight_rows;
mod insight_table;
mod refresh;
mod rows;
mod runtime;
#[cfg(test)]
mod tests;
mod text;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use ratatui::layout::Rect;
use ratatui::text::Line;

use crate::activity::Session;
use crate::changes::ChangeSet;
use crate::snapshot::Snapshot;
use crate::store::Repo;

pub use runtime::run;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Session,
    Entry,
    Detail,
    /// Header of one change set (a guard or race attempt).
    Changes,
    /// One changed file.
    File,
    /// A patch line, or a note under a change set (`file == NOTE_ROW`).
    Patch,
    /// Header of a session's attention findings.
    Attention,
    /// One finding (`set` is its index).
    Finding,
    /// A line under finding `set`, or a closing note (`set == NOTE_ROW`).
    FindingLine,
    /// Header of a session's insights.
    Insights,
    /// One thing to review (`set` is its index).
    Observation,
    /// A line of the evidence behind observation `set`.
    Evidence,
    /// A line of the tool, file and note tables.
    InsightLine,
}

/// `Row::file` of a note line that belongs to the whole change set, and
/// `Row::set` of one that belongs to the whole attention block.
const NOTE_ROW: usize = usize::MAX;

/// One visible line of the flattened tree.
#[derive(Debug, Clone)]
pub struct Row {
    pub kind: RowKind,
    pub session: usize,
    /// Index into the session's entries (unused for session rows).
    pub entry: usize,
    /// Change set and file index for `Changes`, `File` and `Patch` rows;
    /// `set` is the observation index for `Observation` and `Evidence`.
    pub set: usize,
    pub file: usize,
    pub line: Line<'static>,
}

impl Row {
    pub fn text(&self) -> String {
        self.line.spans.iter().map(|s| s.content.as_ref()).collect()
    }
}

/// Trees before and after, and the file path.
type PatchKey = (String, String, String);

pub struct App {
    sessions: Vec<Session>,
    open_sessions: HashSet<usize>,
    open_entries: HashSet<(usize, usize)>,
    selected: usize,
    filter: String,
    filtering: bool,
    mcp_only: bool,
    failed_only: bool,
    body: Cell<Rect>,
    root: std::path::PathBuf,
    stale: bool,
    /// Opened change sets and files, keyed by session label so they survive
    /// sessions moving in the list.
    open_sets: HashSet<(String, usize)>,
    open_files: HashSet<(String, usize, usize)>,
    /// Sessions with opened attention, and the opened findings.
    open_attention: HashSet<String>,
    open_findings: HashSet<(String, String)>,
    attention_cache: RefCell<attention_rows::AttentionCache>,
    /// Sessions with opened insights, and the opened observations.
    open_insights: HashSet<String>,
    open_evidence: HashSet<(String, String)>,
    insight_cache: RefCell<insight_rows::InsightCache>,
    /// Git results are computed on demand from `draw` (which takes `&self`)
    /// and cached: finished snapshots never change.
    change_cache: RefCell<HashMap<String, Rc<Vec<ChangeSet>>>>,
    patch_cache: RefCell<HashMap<PatchKey, Rc<str>>>,
    /// Failed patches, cleared on every refresh tick.
    patch_errors: RefCell<HashMap<PatchKey, Rc<str>>>,
    snapshots: RefCell<Option<Vec<Snapshot>>>,
    repo: Option<Repo>,
    // Set by `draw` (which takes &self): pane width for wrapping and scroll offset.
    width: Cell<usize>,
    offset: Cell<usize>,
}

impl App {
    pub fn new(sessions: Vec<Session>) -> App {
        let mut open_sessions = HashSet::new();
        if !sessions.is_empty() {
            open_sessions.insert(0);
        }
        App {
            sessions,
            open_sessions,
            open_entries: HashSet::new(),
            selected: 0,
            filter: String::new(),
            filtering: false,
            mcp_only: false,
            failed_only: false,
            body: Cell::default(),
            root: Default::default(),
            stale: false,
            open_sets: HashSet::new(),
            open_files: HashSet::new(),
            open_attention: HashSet::new(),
            open_findings: HashSet::new(),
            attention_cache: RefCell::default(),
            open_insights: HashSet::new(),
            open_evidence: HashSet::new(),
            insight_cache: RefCell::default(),
            change_cache: RefCell::default(),
            patch_cache: RefCell::default(),
            patch_errors: RefCell::default(),
            snapshots: RefCell::default(),
            repo: None,
            width: Cell::new(80),
            offset: Cell::new(0),
        }
    }
}
