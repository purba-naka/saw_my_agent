//! Interactive activity browser: sessions -> calls -> detail lines.
//!
//! `App` holds all state and is pure apart from `draw`; `run` is a thin loop
//! (read event -> `App::handle_key` -> draw) so the logic is testable with
//! `TestBackend` and no real terminal.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::{self, Stdout};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarState};
use ratatui::{Frame, Terminal};

use crate::activity::{Entry, Session, Source, describe, is_mcp, mcp_server};
use crate::changes::{self, ChangeSet};
use crate::diff::Change;
use crate::error::{Error, Result, sanitize_diagnostic};
use crate::snapshot::Snapshot;
use crate::store::Repo;
use crate::timefmt::utc;

const HELP: &str = " ↑↓ Move   Enter/Click Details   Tab Filter   / Search   q quit   e/c Expand/Collapse   m MCP   f Failed";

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
}

/// `Row::file` of a note line that belongs to the whole change set.
const NOTE_ROW: usize = usize::MAX;
/// Patch lines shown inline per file; the rest is in `--text --changes --expand`.
const MAX_PATCH_ROWS: usize = 2000;

/// One visible line of the flattened tree.
#[derive(Debug, Clone)]
pub struct Row {
    pub kind: RowKind,
    pub session: usize,
    /// Index into the session's entries (unused for session rows).
    pub entry: usize,
    /// Change set and file index for `Changes`, `File` and `Patch` rows.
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

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

fn clean(s: &str) -> String {
    sanitize_diagnostic(s, 2000).replace('\t', "    ")
}

fn fmt_duration(ms: u64) -> String {
    crate::activity::format_duration(ms)
}

fn clock(ts_ms: u64) -> String {
    utc(ts_ms / 1000)
        .get(11..19)
        .unwrap_or("??:??:??")
        .to_string()
}

/// `mcp__github__create_issue` -> `github›create_issue`.
fn display_tool(tool: &str) -> String {
    match mcp_server(tool) {
        Some(server) if is_mcp(tool) => {
            let name = tool
                .strip_prefix("mcp__")
                .and_then(|r| r.split_once("__"))
                .map_or("", |(_, n)| n);
            format!("{}›{}", clean(server), clean(name))
        }
        _ => clean(tool),
    }
}

fn fit(text: &str, width: usize) -> String {
    let line = Line::raw(text);
    let mut used = 0;
    let mut out = String::new();
    let clipped = line.width() > width;
    for g in line.styled_graphemes(Style::default()) {
        let n = Span::raw(g.symbol).width();
        if used + n + usize::from(clipped) > width {
            break;
        }
        used += n;
        out.push_str(g.symbol);
    }
    if clipped && width > 0 {
        out.push('…');
        used += 1;
    }
    out.push_str(&" ".repeat(width - used));
    out
}

/// Wraps at spaces where possible; continuation lines are indented two
/// columns past the original line so `key: value` blocks stay readable.
fn wrap(text: &str, width: usize, out: &mut Vec<String>) {
    let width = width.max(8);
    for raw in text.split('\n') {
        let indent = raw.len() - raw.trim_start_matches(' ').len();
        let pad = " ".repeat((indent + 2).min(width / 2));
        let mut line = String::new();
        let mut used = 0;
        for word in raw.split_inclusive(' ') {
            let visible = Line::raw(word.trim_end_matches(' ')).width();
            if used + visible > width && !line.trim().is_empty() {
                out.push(line.trim_end().to_string());
                line = pad.clone();
                used = pad.len();
            }
            for g in Line::raw(word).styled_graphemes(Style::default()) {
                let n = Span::raw(g.symbol).width();
                if used + n > width {
                    if g.symbol == " " {
                        continue;
                    }
                    out.push(std::mem::take(&mut line));
                    line = pad.clone();
                    used = pad.len();
                }
                used += n;
                line.push_str(g.symbol);
            }
        }
        out.push(line.trim_end().to_string());
    }
}

fn state(e: &Entry) -> &str {
    match e.state.as_deref() {
        Some(s @ ("running" | "success" | "failed" | "interrupted" | "conflict")) => s,
        None if e.ok == Some(true) => "success",
        None if e.ok == Some(false) => "failed",
        _ => "unknown",
    }
}

fn duration(e: &Entry) -> Option<u64> {
    if state(e) != "running" {
        return e.duration_ms;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    (now.as_millis() as u64).checked_sub(e.ts_ms)
}

/// Parent of each child, and children of each parent in `vis` order.
type Links = (HashMap<usize, usize>, HashMap<usize, Vec<usize>>);

/// Which visible call launched each visible subagent call: hook records link
/// through the Agent call's `launched_agent`, race streams through
/// `parent_call`. Unlinked calls are absent and stay flat. Built in one pass
/// so drawing the tree is linear in the number of calls.
fn link_children(entries: &[Entry], vis: &[usize]) -> Links {
    let mut by_agent = HashMap::new();
    let mut by_call = HashMap::new();
    for &i in vis {
        let e = &entries[i];
        if matches!(e.tool.as_str(), "Agent" | "Task") {
            if let Some(agent) = &e.launched_agent {
                by_agent.insert(agent.as_str(), i);
            }
            if let Some(call) = &e.call_id {
                by_call.insert(call.as_str(), i);
            }
        }
    }
    let mut parents = HashMap::new();
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    for &i in vis {
        let e = &entries[i];
        let parent = e
            .agent_id
            .as_deref()
            .and_then(|a| by_agent.get(a))
            .or_else(|| e.parent_call.as_deref().and_then(|c| by_call.get(c)));
        if let Some(&p) = parent.filter(|&&p| p != i) {
            parents.insert(i, p);
            children.entry(p).or_default().push(i);
        }
    }
    (parents, children)
}

fn columns(
    width: usize,
    row: Option<(&Entry, bool)>,
    root: &std::path::Path,
    prefix: &str,
) -> Line<'static> {
    let mut cells = Vec::new();
    let wide = width >= 72;
    let tool_width = if width >= 110 {
        20
    } else if wide {
        16
    } else {
        (width / 4).min(12)
    };
    let show_duration = width >= 48;
    let mut fields = vec![
        (2, ""),
        (if wide { 8 } else { 0 }, "TIME UTC"),
        (if wide { 11 } else { 1 }, if wide { "STATUS" } else { "S" }),
        (tool_width, "TOOL"),
        (0, "TARGET / ACTION"),
        (if show_duration { 9 } else { 0 }, "DURATION"),
    ];
    let used: usize = fields.iter().filter(|f| f.0 > 0).map(|f| f.0 + 3).sum();
    fields[4].0 = width.saturating_sub(used);
    let mut values: Vec<_> = fields
        .iter()
        .map(|(_, label)| (label.to_string(), Color::LightCyan))
        .collect();
    if let Some((e, open)) = row {
        let (status, color) = match state(e) {
            "running" => (if wide { "▶ RUNNING" } else { "▶" }, Color::Cyan),
            "interrupted" => (if wide { "INTERRUPTED" } else { "!" }, Color::Yellow),
            "conflict" => (if wide { "CONFLICT" } else { "≠" }, Color::LightRed),
            "success" => (if wide { "✓ SUCCESS" } else { "✓" }, Color::Green),
            "failed" => (if wide { "✗ FAILED" } else { "✗" }, Color::LightRed),
            _ => (if wide { "? UNKNOWN" } else { "?" }, Color::Yellow),
        };
        let tool_color = match e.tool.as_str() {
            _ if is_mcp(&e.tool) => Color::Cyan,
            "Bash" | "PowerShell" => Color::LightMagenta,
            "Read" => Color::LightBlue,
            "Edit" => Color::Yellow,
            "Write" => Color::Green,
            _ => Color::White,
        };
        let tool = mcp_server(&e.tool).unwrap_or(&e.tool);
        let target = if let Some((_, method)) = e
            .tool
            .strip_prefix("mcp__")
            .and_then(|s| s.split_once("__"))
        {
            method.to_string()
        } else if e.input["_truncated"] == true {
            format!("Input truncated · {} bytes", e.input["_bytes"])
        } else if let Some(path) = e.input["file_path"].as_str() {
            let path = std::path::Path::new(path);
            path.strip_prefix(root)
                .unwrap_or(path)
                .display()
                .to_string()
        } else if let Some(query) = e.input["query"].as_str() {
            query.to_owned()
        } else {
            let desc = describe(e);
            if desc.starts_with(['{', '[']) {
                "View input".into()
            } else {
                desc
            }
        };
        let target = if e.launch.as_deref() == Some("async_launched") {
            format!("background · {target}")
        } else {
            target
        };
        values = vec![
            (if open { " ▾" } else { " ▸" }.into(), Color::LightCyan),
            (clock(e.ts_ms), Color::Gray),
            (status.into(), color),
            (format!("{prefix}{}", clean(tool)), tool_color),
            (clean(&target).replace('\n', " "), Color::White),
            (duration(e).map_or("—".into(), fmt_duration), Color::Gray),
        ];
    }
    for ((n, _), (value, color)) in fields.into_iter().zip(values) {
        if n == 0 {
            continue;
        }
        if !cells.is_empty() {
            cells.push(Span::styled(" │ ", dim()));
        }
        cells.push(Span::styled(fit(&value, n), Style::default().fg(color)));
    }
    Line::from(cells)
}

fn subagent_label(e: &Entry) -> String {
    if !e.subagent {
        return "no".into();
    }
    let mut label = String::from("yes");
    if let Some(kind) = &e.agent_type {
        label.push_str(&format!(" · {}", clean(kind)));
    }
    if let Some(id) = &e.agent_id {
        label.push_str(&format!(" · id {}", id.chars().take(8).collect::<String>()));
    }
    label
}

fn detail_lines(e: &Entry, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let status = state(e);
    let mut head = vec![
        format!("tool: {}", display_tool(&e.tool)),
        format!("full name: {}", clean(&e.tool)),
        format!("status: {status}"),
        format!(
            "duration: {}",
            duration(e).map_or("unknown".to_string(), fmt_duration)
        ),
        format!("time: {}", utc(e.ts_ms / 1000)),
        format!("subagent: {}", subagent_label(e)),
        e.launched_agent.as_ref().map_or_else(String::new, |id| {
            format!(
                "launched: subagent {}{}",
                id.chars().take(8).collect::<String>(),
                if e.launch.as_deref() == Some("async_launched") {
                    " (background)"
                } else {
                    ""
                }
            )
        }),
    ];
    if let Some(err) = &e.error {
        head.push(format!("error: {}", clean(err)));
    }
    for l in head.into_iter().filter(|l| !l.is_empty()) {
        wrap(&l, width, &mut out);
    }
    if e.input.get("_truncated").is_some() {
        wrap(
            "input was truncated when recorded; showing the preview:",
            width,
            &mut out,
        );
    }
    out.push("input:".to_string());
    if let Some(map) = e.input.as_object() {
        for (key, value) in map {
            let text = value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| serde_json::to_string_pretty(value).unwrap_or_default());
            wrap(
                &format!(
                    "  {}: {}",
                    clean(key),
                    sanitize_diagnostic(&text, 65536).replace('\t', "    ")
                ),
                width,
                &mut out,
            );
        }
    } else {
        wrap(&clean(&e.input.to_string()), width, &mut out);
    }
    out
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
            change_cache: RefCell::default(),
            patch_cache: RefCell::default(),
            patch_errors: RefCell::default(),
            snapshots: RefCell::default(),
            repo: None,
            width: Cell::new(80),
            offset: Cell::new(0),
        }
    }

    fn filters_active(&self) -> bool {
        self.mcp_only || self.failed_only || !self.filter.is_empty()
    }

    fn matches(&self, e: &Entry) -> bool {
        if self.mcp_only && !is_mcp(&e.tool) {
            return false;
        }
        if self.failed_only && state(e) != "failed" {
            return false;
        }
        if self.filter.is_empty() {
            return true;
        }
        let q = self.filter.to_lowercase();
        e.tool.to_lowercase().contains(&q)
            || describe(e).to_lowercase().contains(&q)
            || e.input.to_string().to_lowercase().contains(&q)
    }

    fn visible_entries(&self, si: usize) -> Vec<usize> {
        let s = &self.sessions[si];
        (0..s.entries.len())
            .filter(|&i| self.matches(&s.entries[i]))
            .collect()
    }

    pub fn rows(&self) -> Vec<Row> {
        let width = self.width.get();
        let mut rows = Vec::new();
        for (si, s) in self.sessions.iter().enumerate() {
            let vis = self.visible_entries(si);
            if self.filters_active() && vis.is_empty() {
                continue;
            }
            let open = self.open_sessions.contains(&si);
            let failed = vis
                .iter()
                .filter(|&&i| state(&s.entries[i]) == "failed")
                .count();
            let mcp = vis.iter().filter(|&&i| is_mcp(&s.entries[i].tool)).count();
            let mut spans = vec![
                Span::styled(
                    format!("{} {}", if open { "▾" } else { "▸" }, clean(&s.label)),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  {}", utc(s.started_ms / 1000)), dim()),
                Span::raw(format!("  {} calls", vis.len())),
            ];
            let agents: HashSet<&str> = vis
                .iter()
                .filter_map(|&i| s.entries[i].agent_id.as_deref())
                .collect();
            if !agents.is_empty() {
                spans.push(Span::styled(
                    format!(
                        "  {} subagent{}",
                        agents.len(),
                        if agents.len() == 1 { "" } else { "s" }
                    ),
                    Style::default().fg(Color::LightBlue),
                ));
            }
            if let Some(took) = s
                .ended_ms
                .and_then(|end| end.checked_sub(s.started_ms))
                .filter(|_| s.started_ms > 0)
            {
                spans.push(Span::styled(
                    format!("  ended after {}", fmt_duration(took)),
                    dim(),
                ));
            }
            if failed > 0 {
                spans.push(Span::styled(
                    format!("  {failed} failed"),
                    Style::default().fg(Color::Red),
                ));
            }
            if mcp > 0 {
                spans.push(Span::styled(
                    format!("  {mcp} MCP"),
                    Style::default().fg(Color::Cyan),
                ));
            }
            if s.unreadable_lines > 0 {
                spans.push(Span::styled(
                    format!("  ⚠ {} unreadable lines", s.unreadable_lines),
                    Style::default().fg(Color::Yellow),
                ));
            }
            rows.push(Row {
                kind: RowKind::Session,
                session: si,
                entry: 0,
                set: 0,
                file: 0,
                line: Line::from(spans),
            });
            if !open {
                continue;
            }
            if !self.filters_active() {
                self.push_changes(si, width, &mut rows);
            }
            let (parents, children) = link_children(&s.entries, &vis);
            let mut drawn = HashSet::new();
            for &ei in &vis {
                if !parents.contains_key(&ei) {
                    let flat = if s.entries[ei].subagent { "↳ " } else { "" };
                    self.push_entry(si, ei, flat, &children, &mut drawn, &mut rows);
                }
            }
            // The tree never hides a call: members of an ID cycle (no root)
            // and calls below the depth cap are drawn flat afterwards.
            for &ei in &vis {
                if !drawn.contains(&ei) {
                    let flat = if s.entries[ei].subagent { "↳ " } else { "" };
                    self.push_entry(si, ei, flat, &children, &mut drawn, &mut rows);
                }
            }
        }
        rows
    }

    /// One call, its detail lines, then the subagent calls it launched,
    /// drawn as a tree under it. `drawn` keeps each call to one row even
    /// when links form a cycle.
    fn push_entry(
        &self,
        si: usize,
        ei: usize,
        prefix: &str,
        children: &HashMap<usize, Vec<usize>>,
        drawn: &mut HashSet<usize>,
        rows: &mut Vec<Row>,
    ) {
        if !drawn.insert(ei) {
            return;
        }
        let width = self.width.get();
        let e = &self.sessions[si].entries[ei];
        let open = self.open_entries.contains(&(si, ei));
        let row = |kind, line| Row {
            kind,
            session: si,
            entry: ei,
            set: 0,
            file: 0,
            line,
        };
        rows.push(row(
            RowKind::Entry,
            columns(width, Some((e, open)), &self.root, prefix),
        ));
        if open {
            for l in detail_lines(e, width.saturating_sub(10)) {
                rows.push(row(
                    RowKind::Detail,
                    Line::from(vec![
                        Span::styled("    │  ", Style::default().fg(Color::Cyan)),
                        Span::styled(l, Style::default().fg(Color::Gray)),
                    ]),
                ));
            }
        }
        // Children sit two columns deeper than their parent; the depth is
        // bounded by the prefix so malformed links cannot recurse forever.
        // Calls below the cap are drawn flat by `rows`.
        let indent = prefix.replace(['├', '└', '↳'], " ");
        if indent.chars().count() > 16 {
            return;
        }
        // A child has exactly one parent, so only this call or the flat
        // fallback can have drawn it already.
        let mine: Vec<usize> = children
            .get(&ei)
            .into_iter()
            .flatten()
            .copied()
            .filter(|c| !drawn.contains(c))
            .collect();
        for (n, &child) in mine.iter().enumerate() {
            let branch = if n + 1 == mine.len() { "└ " } else { "├ " };
            self.push_entry(
                si,
                child,
                &format!("{indent}{branch}"),
                children,
                drawn,
                rows,
            );
        }
    }

    /// `Rc` so `rows()`, which runs on every key and frame, shares the
    /// cached sets instead of deep-cloning them.
    fn sets_for(&self, si: usize) -> Rc<Vec<ChangeSet>> {
        let s = &self.sessions[si];
        if let Some(sets) = self.change_cache.borrow().get(&s.label) {
            return Rc::clone(sets);
        }
        let Some(repo) = &self.repo else {
            return Rc::default();
        };
        let needs_snapshots = s.source == Source::Guard
            || (s.source == Source::Hook && !changes::guard_ids(s).is_empty());
        if needs_snapshots && self.snapshots.borrow().is_none() {
            *self.snapshots.borrow_mut() = Some(crate::snapshot::list(repo).unwrap_or_default());
        }
        let sets = {
            let snapshots = self.snapshots.borrow();
            Rc::new(changes::for_session(
                repo,
                s,
                snapshots.as_deref().unwrap_or_default(),
            ))
        };
        self.change_cache
            .borrow_mut()
            .insert(s.label.clone(), Rc::clone(&sets));
        sets
    }

    /// Only successful patches are cached for good. Errors are kept until
    /// the next refresh tick, so a transient Git error is retried without
    /// spawning Git on every frame.
    fn patch_for(&self, set: &ChangeSet, change: &Change) -> Rc<str> {
        let key = (
            set.from.clone().unwrap_or_default(),
            set.to.clone().unwrap_or_default(),
            change.path.clone(),
        );
        if let Some(text) = self.patch_cache.borrow().get(&key) {
            return Rc::clone(text);
        }
        if let Some(text) = self.patch_errors.borrow().get(&key) {
            return Rc::clone(text);
        }
        let Some(repo) = &self.repo else {
            return "Patch unavailable: no repository.".into();
        };
        let (text, cache) = match changes::file_patch(repo, set, change) {
            Ok(text) => (Rc::<str>::from(text), &self.patch_cache),
            Err(e) => (
                sanitize_diagnostic(&e.to_string(), 400).into(),
                &self.patch_errors,
            ),
        };
        cache.borrow_mut().insert(key, Rc::clone(&text));
        text
    }

    fn push_changes(&self, si: usize, width: usize, rows: &mut Vec<Row>) {
        let label = &self.sessions[si].label;
        let row = |kind, set, file, line| Row {
            kind,
            session: si,
            entry: 0,
            set,
            file,
            line,
        };
        let cyan = Style::default().fg(Color::LightCyan);
        for (k, set) in self.sets_for(si).iter().enumerate() {
            let open = self.open_sets.contains(&(label.clone(), k));
            let origin = Span::styled(format!("  {}", clean(&set.origin)), dim());
            let line = match &set.changes {
                Some(list) if !list.is_empty() => {
                    let c = crate::diff::counts(list);
                    Line::from(vec![
                        Span::styled(
                            format!("  {} Changes", if open { "▾" } else { "▸" }),
                            cyan.add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(format!(
                            "  {} file{}",
                            list.len(),
                            if list.len() == 1 { "" } else { "s" }
                        )),
                        Span::styled(format!("  +{}", c.added), Style::default().fg(Color::Green)),
                        Span::styled(
                            format!(" ~{}", c.modified),
                            Style::default().fg(Color::Yellow),
                        ),
                        Span::styled(
                            format!(" -{}", c.deleted),
                            Style::default().fg(Color::LightRed),
                        ),
                        origin,
                    ])
                }
                Some(_) => Line::from(vec![
                    Span::styled("  · Changes", cyan),
                    Span::raw("  no files changed"),
                    origin,
                ]),
                None => Line::from(vec![
                    Span::styled("  · Changes", cyan),
                    Span::styled(
                        format!("  {}", clean(set.note.as_deref().unwrap_or("not known"))),
                        Style::default().fg(Color::Yellow),
                    ),
                ]),
            };
            rows.push(row(RowKind::Changes, k, 0, line));
            let (true, Some(list)) = (open, &set.changes) else {
                continue;
            };
            if set.origin.starts_with("guard ") {
                rows.push(row(
                    RowKind::Patch,
                    k,
                    NOTE_ROW,
                    Line::from(Span::styled(
                        "      Whole working tree during the guarded command, not only the agent's edits.",
                        dim(),
                    )),
                ));
            }
            for (f, change) in list.iter().enumerate() {
                let shown = self.open_files.contains(&(label.clone(), k, f));
                let letter = change.letter();
                let color = match letter {
                    'A' => Color::Green,
                    'D' => Color::LightRed,
                    _ => Color::Yellow,
                };
                rows.push(row(
                    RowKind::File,
                    k,
                    f,
                    Line::from(vec![
                        Span::styled(format!("    {} ", if shown { "▾" } else { "▸" }), cyan),
                        Span::styled(
                            letter.to_string(),
                            Style::default().fg(color).add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(format!("  {}", clean(&change.path))),
                    ]),
                ));
                if !shown {
                    continue;
                }
                let patch = self.patch_for(set, change);
                let mut lines = patch.lines();
                for text in lines.by_ref().take(MAX_PATCH_ROWS) {
                    let style = match changes::patch_line_color(text) {
                        Some(crate::style::GREEN) => Style::default().fg(Color::Green),
                        Some(crate::style::RED) => Style::default().fg(Color::LightRed),
                        Some(crate::style::CYAN) => Style::default().fg(Color::Cyan),
                        Some(_) => Style::default().add_modifier(Modifier::BOLD),
                        None => Style::default().fg(Color::Gray),
                    };
                    let shown_text = fit(text, width.saturating_sub(10));
                    rows.push(row(
                        RowKind::Patch,
                        k,
                        f,
                        Line::from(vec![
                            Span::styled("      │ ", Style::default().fg(Color::Cyan)),
                            Span::styled(shown_text.trim_end().to_owned(), style),
                        ]),
                    ));
                }
                let rest = lines.count();
                if rest > 0 {
                    rows.push(row(
                        RowKind::Patch,
                        k,
                        f,
                        Line::from(Span::styled(
                            format!(
                                "      … {} more lines: saw-my-agent activity \"{}\" --text --changes --expand",
                                rest,
                                clean(label)
                            ),
                            Style::default().fg(Color::Yellow),
                        )),
                    ));
                }
            }
        }
    }

    /// Moves the selection to the first row matching `want`, if any.
    fn select_where(&mut self, want: impl Fn(&Row) -> bool) {
        if let Some(i) = self.rows().iter().position(want) {
            self.selected = i;
        }
    }

    fn label(&self, si: usize) -> String {
        self.sessions[si].label.clone()
    }

    fn clamp(&mut self) {
        let n = self.rows().len();
        self.selected = self.selected.min(n.saturating_sub(1));
    }

    fn current(&self) -> Option<Row> {
        self.rows().into_iter().nth(self.selected)
    }

    /// Re-select the row for a session/entry after the tree changed.
    fn select_key(&mut self, kind: RowKind, si: usize, ei: usize) {
        let rows = self.rows();
        self.selected = rows
            .iter()
            .position(|r| {
                r.kind == kind && r.session == si && (kind == RowKind::Session || r.entry == ei)
            })
            .unwrap_or_else(|| self.selected.min(rows.len().saturating_sub(1)));
    }

    /// Applies a filter change and keeps the row that was selected before
    /// it, if it is still visible.
    fn refilter(&mut self, change: impl FnOnce(&mut App)) {
        let before = self.current();
        change(self);
        match before {
            Some(r) => {
                // Filters hide change rows, so those fall back to their session.
                let kind = match r.kind {
                    RowKind::Detail => RowKind::Entry,
                    RowKind::Changes | RowKind::File | RowKind::Patch => RowKind::Session,
                    other => other,
                };
                self.select_key(kind, r.session, r.entry);
            }
            None => self.selected = 0,
        }
        self.clamp();
    }

    fn toggle(&mut self, expand_only: bool) {
        let Some(r) = self.current() else { return };
        match r.kind {
            RowKind::Session => {
                if !self.open_sessions.insert(r.session) && !expand_only {
                    self.open_sessions.remove(&r.session);
                }
            }
            RowKind::Entry => {
                let k = (r.session, r.entry);
                if !self.open_entries.insert(k) && !expand_only {
                    self.open_entries.remove(&k);
                }
            }
            RowKind::Detail => {
                if !expand_only {
                    self.open_entries.remove(&(r.session, r.entry));
                    self.select_key(RowKind::Entry, r.session, r.entry);
                }
            }
            RowKind::Changes => {
                let known = self
                    .sets_for(r.session)
                    .get(r.set)
                    .and_then(|s| s.changes.as_ref())
                    .is_some_and(|c| !c.is_empty());
                let k = (self.label(r.session), r.set);
                if known && !self.open_sets.insert(k.clone()) && !expand_only {
                    self.open_sets.remove(&k);
                }
            }
            RowKind::File => {
                let k = (self.label(r.session), r.set, r.file);
                if !self.open_files.insert(k.clone()) && !expand_only {
                    self.open_files.remove(&k);
                }
            }
            RowKind::Patch => {
                if !expand_only {
                    self.close_patch(&r);
                }
            }
        }
        self.clamp();
    }

    /// Closes the file (or, for a note, the change set) a patch row belongs to.
    fn close_patch(&mut self, r: &Row) {
        let label = self.label(r.session);
        if r.file == NOTE_ROW {
            self.open_sets.remove(&(label, r.set));
            self.select_where(|x| {
                x.kind == RowKind::Changes && x.session == r.session && x.set == r.set
            });
        } else {
            self.open_files.remove(&(label, r.set, r.file));
            self.select_where(|x| {
                x.kind == RowKind::File
                    && x.session == r.session
                    && x.set == r.set
                    && x.file == r.file
            });
        }
    }

    fn collapse(&mut self) {
        let Some(r) = self.current() else { return };
        match r.kind {
            RowKind::Session => {
                self.open_sessions.remove(&r.session);
            }
            RowKind::Entry => {
                if !self.open_entries.remove(&(r.session, r.entry)) {
                    self.select_key(RowKind::Session, r.session, 0);
                }
            }
            RowKind::Detail => {
                self.open_entries.remove(&(r.session, r.entry));
                self.select_key(RowKind::Entry, r.session, r.entry);
            }
            RowKind::Changes => {
                if !self.open_sets.remove(&(self.label(r.session), r.set)) {
                    self.select_key(RowKind::Session, r.session, 0);
                }
            }
            RowKind::File => {
                if !self
                    .open_files
                    .remove(&(self.label(r.session), r.set, r.file))
                {
                    self.select_where(|x| {
                        x.kind == RowKind::Changes && x.session == r.session && x.set == r.set
                    });
                }
            }
            RowKind::Patch => self.close_patch(&r),
        }
        self.clamp();
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        if self.filtering {
            match key.code {
                KeyCode::Enter => self.filtering = false,
                KeyCode::Esc => {
                    self.filtering = false;
                    self.refilter(|a| a.filter.clear());
                }
                KeyCode::Backspace => {
                    self.refilter(|a| {
                        a.filter.pop();
                    });
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.refilter(|a| a.filter.push(c));
                }
                _ => {}
            }
            return Action::None;
        }
        let last = self.rows().len().saturating_sub(1);
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Action::Quit,
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.selected = (self.selected + 1).min(last),
            KeyCode::PageUp => {
                self.selected = self
                    .selected
                    .saturating_sub(self.body.get().height.max(1) as usize)
            }
            KeyCode::PageDown => {
                self.selected = (self.selected + self.body.get().height.max(1) as usize).min(last)
            }
            KeyCode::Tab => {
                self.refilter(|a| {
                    (a.mcp_only, a.failed_only) = match (a.mcp_only, a.failed_only) {
                        (false, false) => (true, false),
                        (true, false) => (false, true),
                        _ => (false, false),
                    };
                });
            }
            KeyCode::Char('g') | KeyCode::Home => self.selected = 0,
            KeyCode::Char('G') | KeyCode::End => self.selected = last,
            KeyCode::Enter | KeyCode::Char(' ') => self.toggle(false),
            KeyCode::Right | KeyCode::Char('l') => self.toggle(true),
            KeyCode::Left | KeyCode::Char('h') => self.collapse(),
            KeyCode::Char('e') => {
                for si in 0..self.sessions.len() {
                    self.open_sessions.insert(si);
                    for ei in self.visible_entries(si) {
                        self.open_entries.insert((si, ei));
                    }
                }
            }
            KeyCode::Char('c') => {
                self.open_sessions.clear();
                self.open_entries.clear();
                self.open_sets.clear();
                self.open_files.clear();
            }
            KeyCode::Char('/') => self.filtering = true,
            KeyCode::Char('m') => {
                self.refilter(|a| a.mcp_only = !a.mcp_only);
            }
            KeyCode::Char('f') => {
                self.refilter(|a| a.failed_only = !a.failed_only);
            }
            _ => {}
        }
        self.clamp();
        Action::None
    }

    fn mouse(&mut self, mouse: MouseEvent) {
        let body = self.body.get();
        if !body.contains((mouse.column, mouse.row).into()) {
            return;
        }
        let len = self.rows().len();
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let i = self.offset.get() + (mouse.row - body.y) as usize;
                if i < len {
                    self.selected = i;
                    self.toggle(false);
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let max = len.saturating_sub(body.height as usize);
                let offset = if mouse.kind == MouseEventKind::ScrollDown {
                    (self.offset.get() + 3).min(max)
                } else {
                    self.offset.get().saturating_sub(3)
                };
                self.offset.set(offset);
                self.selected = self
                    .selected
                    .clamp(offset, offset + body.height as usize - 1);
            }
            _ => {}
        }
    }

    fn refresh(&mut self, next: Result<Vec<Session>>) {
        self.stale = next.is_err();
        let Ok(next) = next else { return };
        self.patch_errors.borrow_mut().clear();
        // Before the equality check: a guard can finish while its hook
        // session stays unchanged.
        let dropped = self.forget_changing_sets(&next);
        if next == self.sessions {
            return;
        }
        let rows = self.rows();
        let selected = rows.get(self.selected);
        let is_change =
            |r: &Row| matches!(r.kind, RowKind::Changes | RowKind::File | RowKind::Patch);
        let change_anchor = selected
            .filter(|r| is_change(r))
            .map(|r| (r.kind, self.label(r.session), r.set, r.file));
        // How far into a detail block or a patch the selection was, so it
        // stays on the same line instead of jumping to the first one.
        let before = &rows[..self.selected.min(rows.len())];
        let detail_offset = before
            .iter()
            .rev()
            .take_while(|r| r.kind == RowKind::Detail)
            .count();
        let patch_offset = selected
            .filter(|r| r.kind == RowKind::Patch)
            .map_or(0, |sel| {
                before
                    .iter()
                    .rev()
                    .take_while(|r| {
                        r.kind == RowKind::Patch
                            && r.session == sel.session
                            && r.set == sel.set
                            && r.file == sel.file
                    })
                    .count()
            });
        let positions: std::collections::HashMap<_, _> = next
            .iter()
            .enumerate()
            .map(|(i, s)| (&s.label, i))
            .collect();
        let remap = |i: usize| positions.get(&self.sessions[i].label).copied();
        let remap_entry = |i: usize, j: usize| {
            let new_i = remap(i)?;
            let old = self.sessions[i].entries.get(j)?;
            let entries = &next[new_i].entries;
            let new_j = if let Some(id) = &old.call_id {
                entries.iter().position(|e| {
                    e.call_id.as_ref() == Some(id)
                        && e.agent_id == old.agent_id
                        && e.guard_id == old.guard_id
                })?
            } else {
                // Legacy rows have no ID; prefer their original slot for identical records.
                if entries.get(j) == Some(old) {
                    j
                } else {
                    entries.iter().position(|e| e == old)?
                }
            };
            Some((new_i, new_j))
        };
        self.open_sessions = self
            .open_sessions
            .iter()
            .filter_map(|&i| remap(i))
            .collect();
        self.open_entries = self
            .open_entries
            .iter()
            .filter_map(|&(i, j)| remap_entry(i, j))
            .collect();
        for (i, s) in next.iter().enumerate() {
            if !self.sessions.iter().any(|old| old.label == s.label) {
                self.open_sessions.insert(i);
            }
        }
        // Change rows carry `entry: 0` even in sessions without calls; they
        // are found again through `change_anchor`, with the session as fallback.
        let anchor = selected.and_then(|r| {
            if r.kind != RowKind::Session
                && !is_change(r)
                && let Some((i, j)) = remap_entry(r.session, r.entry)
            {
                return Some((r.kind, i, j));
            }
            Some((RowKind::Session, remap(r.session)?, 0))
        });
        self.sessions = next;
        // `rows()` above ran on the old sessions and may have cached their
        // sets again.
        if !dropped.is_empty() {
            let mut cache = self.change_cache.borrow_mut();
            for label in &dropped {
                cache.remove(label);
            }
            *self.snapshots.borrow_mut() = None;
        }
        if let Some((kind, i, j)) = anchor {
            self.select_key(kind, i, j);
            if kind == RowKind::Detail {
                let rows = self.rows();
                let target = self.selected + detail_offset;
                if rows
                    .get(target)
                    .is_some_and(|r| r.kind == kind && r.session == i && r.entry == j)
                {
                    self.selected = target;
                }
            }
        } else {
            self.clamp();
        }
        if let Some((kind, label, set, file)) = change_anchor {
            let rows = self.rows();
            let same = |x: &Row| {
                x.kind == kind
                    && self.sessions[x.session].label == label
                    && x.set == set
                    && (kind == RowKind::Changes || x.file == file)
            };
            if let Some(i) = rows.iter().position(same) {
                let target = i + patch_offset;
                self.selected = if rows.get(target).is_some_and(same) {
                    target
                } else {
                    i
                };
            }
        }
    }

    /// Drops cached change sets that may still change: a guard or race that
    /// was unfinished or unknown, or a hook session that started a new
    /// guard. Returns the dropped labels. Only sets already in the cache (the
    /// ones shown) are recomputed, so the cost per tick stays bounded.
    fn forget_changing_sets(&self, next: &[Session]) -> Vec<String> {
        let still_open = |c: &ChangeSet| c.note.as_deref() == Some(changes::STILL_RUNNING);
        // An unknown guard or race set can become known without its session
        // changing (guard finishing, snapshot written after the record).
        let may_resolve = |c: &ChangeSet| c.changes.is_none() && c.origin != "none";
        let mut dropped = Vec::new();
        self.change_cache.borrow_mut().retain(|label, sets| {
            let keep = next.iter().find(|s| &s.label == label).is_some_and(|new| {
                let old = self.sessions.iter().find(|s| &s.label == label);
                let origins: Vec<String> = changes::guard_ids(new)
                    .into_iter()
                    .map(|id| format!("guard {id}"))
                    .collect();
                let same_guards = new.source != Source::Hook
                    || origins.is_empty()
                    || sets.iter().map(|c| &c.origin).eq(origins.iter());
                let unknown = sets.iter().any(|c| c.changes.is_none());
                same_guards
                    && !sets.iter().any(still_open)
                    && !sets.iter().any(may_resolve)
                    && !(unknown && old != Some(new))
            });
            if !keep {
                dropped.push(label.clone());
            }
            keep
        });
        *self.snapshots.borrow_mut() = None;
        dropped
    }

    fn header(&self) -> Line<'static> {
        let calls: usize = self.sessions.iter().map(|s| s.entries.len()).sum();
        let all = || self.sessions.iter().flat_map(|s| s.entries.iter());
        let failed = all().filter(|e| state(e) == "failed").count();
        let mcp = all().filter(|e| is_mcp(&e.tool)).count();
        let success = all().filter(|e| state(e) == "success").count();
        let running = all().filter(|e| state(e) == "running").count();
        let mut spans = vec![
            Span::styled(
                if self.stale {
                    " STALE: refresh failed "
                } else {
                    " LIVE "
                },
                Style::default()
                    .bg(if self.stale { Color::Red } else { Color::Cyan })
                    .fg(Color::Black),
            ),
            Span::raw(format!(
                "  {} sessions   {calls} calls   {running} running   ",
                self.sessions.len()
            )),
            Span::styled(
                format!("{success} success   "),
                Style::default().fg(Color::Green),
            ),
            Span::styled(
                format!("{failed} failed   "),
                Style::default().fg(Color::LightRed),
            ),
            Span::styled(format!("{mcp} MCP"), Style::default().fg(Color::Cyan)),
        ];
        spans.push(Span::raw(format!(
            "   {} subagent calls",
            all().filter(|e| e.subagent).count()
        )));
        Line::from(spans)
    }
    fn filters(&self) -> Line<'static> {
        let mut spans = vec![Span::raw(" Activity   ")];
        let mut flags = Vec::new();
        if self.mcp_only {
            flags.push("[MCP only]".to_string());
        }
        if self.failed_only {
            flags.push("[failed only]".to_string());
        }
        if self.filtering {
            flags.push(format!("[/{}_]", clean(&self.filter)));
        } else if !self.filter.is_empty() {
            flags.push(format!("[filter: {}]", clean(&self.filter)));
        }
        if flags.is_empty() {
            flags.push("[All]   Tab: MCP / Failed   / Search".into());
        }
        if !flags.is_empty() {
            spans.push(Span::styled(
                format!("  {}", flags.join(" ")),
                Style::default().fg(Color::Yellow),
            ));
        }
        Line::from(spans)
    }

    pub fn draw(&self, frame: &mut Frame) {
        let [head, filters, labels, body, foot] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        self.body.set(body);
        self.width.set(body.width.saturating_sub(1) as usize);
        frame.render_widget(Paragraph::new(self.header()), head);
        frame.render_widget(Paragraph::new(self.filters()), filters);
        frame.render_widget(
            Paragraph::new(columns(self.width.get(), None, &self.root, "")).style(
                Style::default()
                    .bg(Color::Rgb(27, 43, 60))
                    .add_modifier(Modifier::BOLD),
            ),
            labels,
        );
        frame.render_widget(
            Paragraph::new(HELP).style(Style::default().fg(Color::Gray).bg(Color::Rgb(27, 43, 60))),
            foot,
        );

        let rows = self.rows();
        if self.sessions.is_empty() {
            frame.render_widget(
                Paragraph::new(
                    "No recorded activity yet.\n\nRun `saw-my-agent hook --install` to record Claude Code tool calls,\nor use `saw-my-agent race` to run agents and capture what they do.\n\nPress q to quit.",
                ),
                body,
            );
            return;
        }
        if rows.is_empty() {
            frame.render_widget(Paragraph::new("Nothing matches the current filters."), body);
            return;
        }
        let items = rows.iter().map(|r| {
            let item = ListItem::new(r.line.clone());
            if r.kind == RowKind::Session {
                item.style(Style::default().bg(Color::Rgb(22, 32, 44)))
            } else {
                item
            }
        });
        let list = List::new(items).highlight_style(
            Style::default()
                .bg(Color::Rgb(34, 65, 102))
                .add_modifier(Modifier::BOLD),
        );
        let mut state = ListState::default().with_offset(self.offset.get());
        state.select(Some(self.selected.min(rows.len() - 1)));
        frame.render_stateful_widget(list, body, &mut state);
        self.offset.set(state.offset());
        if rows.len() > body.height as usize && !body.is_empty() {
            let mut scroll =
                ScrollbarState::new(rows.len().saturating_sub(body.height as usize) + 1)
                    .position(state.offset());
            frame.render_stateful_widget(Scrollbar::default(), body, &mut scroll);
        }
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<TerminalGuard> {
        enable_raw_mode()?;
        if let Err(e) = execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture) {
            restore_terminal();
            return Err(e);
        }
        Ok(TerminalGuard)
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn event_loop(
    app: &mut App,
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    reload: impl Fn() -> Result<Vec<Session>>,
) -> io::Result<()> {
    let mut tick = Instant::now();
    let interval = Duration::from_secs(2);
    loop {
        if tick.elapsed() >= interval {
            app.refresh(reload());
            tick = Instant::now();
        }
        terminal.draw(|f| app.draw(f))?;
        while event::poll(interval.saturating_sub(tick.elapsed()))? {
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    if app.handle_key(k) == Action::Quit {
                        return Ok(());
                    }
                }
                Event::Mouse(m)
                    if matches!(
                        m.kind,
                        MouseEventKind::Down(MouseButton::Left)
                            | MouseEventKind::ScrollDown
                            | MouseEventKind::ScrollUp
                    ) =>
                {
                    app.mouse(m)
                }
                Event::Resize(..) => {}
                _ if tick.elapsed() < interval => continue,
                _ => {}
            }
            break;
        }
    }
}

pub fn run(
    sessions: Vec<Session>,
    repo: &Repo,
    reload: impl Fn() -> Result<Vec<Session>>,
) -> Result<()> {
    let mut app = App::new(sessions);
    app.root = repo.root().to_owned();
    app.repo = Some(repo.clone());
    with_terminal_hook(restore_terminal, || {
        let _guard =
            TerminalGuard::enter().map_err(|e| Error::io("starting the terminal UI", e))?;
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))
            .map_err(|e| Error::io("starting the terminal UI", e))?;
        event_loop(&mut app, &mut terminal, reload).map_err(|e| Error::io("terminal UI", e))
    })
}

fn with_terminal_hook(cleanup: fn(), run: impl FnOnce() -> Result<()>) -> Result<()> {
    use std::panic;

    let prev = Arc::new(panic::take_hook());
    let for_hook = Arc::clone(&prev);
    panic::set_hook(Box::new(move |info| {
        cleanup();
        for_hook(info);
    }));
    // set_hook cannot run during unwinding. Restore before propagating the panic.
    let result = panic::catch_unwind(panic::AssertUnwindSafe(run));
    drop(panic::take_hook());
    panic::set_hook(Arc::into_inner(prev).expect("temporary hook was dropped"));
    result.unwrap_or_else(|payload| panic::resume_unwind(payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::Source;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;

    #[test]
    fn restores_hook_after_unwind() {
        use std::panic;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        // Panic hooks are process-wide; isolate both the hook and the probe panic.
        const CHILD: &str = "SMA_TUI_HOOK_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tui::tests::restores_hook_after_unwind"])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        static CLEANUPS: AtomicUsize = AtomicUsize::new(0);
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        panic::set_hook(Box::new(|_| {
            CALLS.fetch_add(1, SeqCst);
        }));
        let result = panic::catch_unwind(|| {
            with_terminal_hook(
                || {
                    CLEANUPS.fetch_add(1, SeqCst);
                },
                || panic!("UI panic"),
            )
        });
        assert!(result.is_err());
        assert_eq!(CLEANUPS.load(SeqCst), 1);
        assert_eq!(CALLS.load(SeqCst), 1);
        let _ = panic::catch_unwind(|| panic!("probe"));
        assert_eq!(CLEANUPS.load(SeqCst), 1);
        assert_eq!(CALLS.load(SeqCst), 2);
    }

    fn entry(tool: &str, input: serde_json::Value, ok: Option<bool>) -> Entry {
        Entry {
            v: 1,
            ts_ms: 1_700_000_000_000,
            tool: tool.into(),
            input,
            ok,
            duration_ms: Some(1500),
            error: None,
            subagent: false,
            state: None,
            call_id: None,
            agent_id: None,
            agent_type: None,
            guard_id: None,
            ..Entry::default()
        }
    }

    fn fixture() -> Vec<Session> {
        let mut bad = entry("Bash", json!({"command": "cargo test"}), Some(false));
        bad.error = Some("boom \u{1b}[31mred".into());
        vec![
            Session {
                ended_ms: None,
                lifecycle: vec![],
                source: Source::Hook,
                label: "hook abc".into(),
                started_ms: 1_700_000_000_000,
                entries: vec![
                    entry("Read", json!({"file_path": "src/a.rs"}), Some(true)),
                    bad,
                    entry(
                        "mcp__github__create_issue",
                        json!({"title": "Hi"}),
                        Some(true),
                    ),
                    entry("Grep", json!({"pattern": "foo"}), None),
                ],
                unreadable_lines: 0,
            },
            Session {
                ended_ms: None,
                lifecycle: vec![],
                source: Source::Race,
                label: "race r/1".into(),
                started_ms: 1_700_000_100_000,
                entries: vec![entry("Edit", json!({"file_path": "b.rs"}), Some(true))],
                unreadable_lines: 2,
            },
        ]
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn texts(app: &App) -> Vec<String> {
        app.rows().iter().map(Row::text).collect()
    }

    fn render(app: &App) -> String {
        let mut t = Terminal::new(TestBackend::new(140, 24)).unwrap();
        t.draw(|f| app.draw(f)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn default_collapsed_and_expand_by_keys() {
        let mut app = App::new(fixture());
        let t = texts(&app);
        assert_eq!(t.len(), 6); // 2 sessions + 4 entries of the first
        assert!(t[0].starts_with("▾ hook abc"));
        assert!(t[5].starts_with("▸ race r/1"));
        assert!(t[5].contains("unreadable"));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.rows().len() > 6);
        assert!(app.rows().iter().any(|r| r.kind == RowKind::Detail));
        app.handle_key(key(KeyCode::Left));
        assert_eq!(app.rows().len(), 6);
        app.handle_key(key(KeyCode::Char('c')));
        assert_eq!(app.rows().len(), 2);
        app.handle_key(key(KeyCode::Char('e')));
        assert!(app.rows().len() > 6);
    }

    #[test]
    fn filters() {
        let mut app = App::new(fixture());
        app.handle_key(key(KeyCode::Char('/')));
        for c in "GREP".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        let t = texts(&app);
        assert_eq!(t.len(), 2);
        assert!(t[1].contains("Grep"));
        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.rows().len(), 6);
        app.handle_key(key(KeyCode::Char('m')));
        let t = texts(&app);
        assert_eq!(t.len(), 2);
        assert!(t[1].contains("github") && t[1].contains("create_issue"));
        app.handle_key(key(KeyCode::Char('m')));
        app.handle_key(key(KeyCode::Char('f')));
        let t = texts(&app);
        assert_eq!(t.len(), 2);
        assert!(t[1].contains("✗") && t[1].contains("Bash"));
        assert!(render(&app).contains("[failed only]"));
    }

    #[test]
    fn selection_valid_after_filtering_to_nothing() {
        let mut app = App::new(fixture());
        app.handle_key(key(KeyCode::Char('G')));
        app.handle_key(key(KeyCode::Char('/')));
        for c in "zzzz-nope".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert!(app.rows().is_empty());
        assert_eq!(app.selected, 0);
        assert!(render(&app).contains("Nothing matches"));
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.rows().is_empty());
        assert_eq!(app.handle_key(key(KeyCode::Esc)), Action::Quit);
    }

    #[test]
    fn detail_has_pretty_input_and_escaped_controls() {
        let mut app = App::new(fixture());
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down)); // the failed Bash call
        app.handle_key(key(KeyCode::Enter));
        let all = texts(&app).join("\n");
        assert!(all.contains("command: cargo test"));
        assert!(all.contains("status: failed"));
        assert!(all.contains("\\u{1b}[31mred"));
        assert!(!all.contains('\u{1b}'));
    }

    #[test]
    fn truncated_input_is_announced() {
        let e = entry(
            "Write",
            json!({"_truncated": true, "preview": "abc"}),
            Some(true),
        );
        let l = detail_lines(&e, 80).join("\n");
        assert!(l.contains("truncated"));
        assert!(l.contains("preview"));
    }

    #[test]
    fn renders_label_tool_and_footer() {
        let out = render(&App::new(fixture()));
        assert!(out.contains("hook abc"));
        assert!(out.contains("Read"));
        assert!(out.contains("q quit"));
        assert!(out.contains("2 sessions"));
    }

    #[test]
    fn empty_state() {
        let out = render(&App::new(Vec::new()));
        assert!(out.contains("No recorded activity yet"));
        assert!(out.contains("hook --install"));
        assert!(out.contains("race"));
    }

    #[test]
    fn running_call_follows_identity_through_completion() {
        let mut sessions = fixture();
        let e = &mut sessions[0].entries[0];
        e.state = Some("running".into());
        e.call_id = Some("a".into());
        e.ts_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            - 3000;
        assert!(duration(e).unwrap() >= 3000);
        let mut app = App::new(sessions.clone());
        assert!(render(&app).contains("RUNNING"));
        app.select_key(RowKind::Entry, 0, 0);
        app.toggle(true);
        app.filter = "Read".into();
        let mut other = sessions[0].entries[0].clone();
        other.agent_id = Some("other".into());
        sessions[0].entries[0].state = Some("conflict".into());
        sessions[0].entries.insert(0, other);
        sessions.reverse();
        app.refresh(Ok(sessions));
        let row = app.current().unwrap();
        assert_eq!((row.session, row.entry), (1, 1));
        assert!(app.open_entries.contains(&(1, 1)));
        assert_eq!(app.filter, "Read");
        assert!(render(&app).contains("CONFLICT"));
        assert!(app.header().to_string().contains("2 success"));
    }

    #[test]
    fn table_mouse_and_live_refresh() {
        let mut app = App::new(fixture());
        let view = render(&app);
        assert!(view.contains("TIME UTC") && view.contains("DURATION"));
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: app.body.get().y + 1,
            modifiers: KeyModifiers::NONE,
        };
        app.mouse(click);
        assert!(render(&app).contains("file_path: src/a.rs"));
        let mut next = fixture();
        next.reverse();
        app.refresh(Ok(next));
        assert_eq!(app.current().unwrap().session, 1);
        assert!(app.open_entries.contains(&(1, 0)));
        app.refresh(Err(Error::Operational("offline".into())));
        assert!(render(&app).contains("STALE"));
        app.handle_key(key(KeyCode::Tab));
        assert!(app.mcp_only);
        app.handle_key(key(KeyCode::Tab));
        assert!(app.failed_only && !app.mcp_only);
    }

    #[test]
    fn responsive_columns_and_multiline_code() {
        let e = entry(
            "mcp__playwright__browser_run_code",
            json!({"code":"first\nsecond"}),
            Some(true),
        );
        for w in [40, 60, 72, 110] {
            let row = columns(w, Some((&e, false)), std::path::Path::new(""), "");
            assert_eq!(row.width(), w);
            assert!(!row.to_string().contains("first"));
        }
        assert!(detail_lines(&e, 80).iter().any(|l| l == "second"));
        assert_eq!(Line::raw(fit("中文中文", 5)).width(), 5);
    }

    #[test]
    fn details_wrap_at_words_with_an_indent() {
        let mut out = Vec::new();
        wrap("  prompt: alpha beta gamma delta epsilon", 20, &mut out);
        assert!(out.len() > 1);
        for l in &out {
            assert!(Line::raw(l.as_str()).width() <= 20, "{l:?}");
        }
        assert!(out[1..].iter().all(|l| l.starts_with("    ")), "{out:?}");
        let words: Vec<&str> = out.iter().flat_map(|l| l.split_whitespace()).collect();
        assert_eq!(
            words,
            ["prompt:", "alpha", "beta", "gamma", "delta", "epsilon"]
        );
        let mut long = Vec::new();
        wrap(&"x".repeat(50), 12, &mut long);
        assert!(long.iter().all(|l| Line::raw(l.as_str()).width() <= 12));
        assert_eq!(long.concat().replace(' ', ""), "x".repeat(50));
    }

    #[test]
    fn subagents_show_their_kind_and_sessions_their_length() {
        let mut sessions = fixture();
        sessions[0].ended_ms = Some(sessions[0].started_ms + 132_000);
        let e = &mut sessions[0].entries[0];
        e.subagent = true;
        e.agent_id = Some("a1b2c3d4e5".into());
        e.agent_type = Some("general-purpose".into());
        let detail = detail_lines(e, 80);
        assert!(detail.contains(&"subagent: yes · general-purpose · id a1b2c3d4".to_string()));
        let app = App::new(sessions);
        let head = &texts(&app)[0];
        assert!(
            head.contains("1 subagent") && head.contains("ended after 2m12s"),
            "{head}"
        );
        assert!(texts(&app).iter().any(|r| r.contains("↳ Read")));
    }

    fn change(path: &str, status: crate::diff::Status) -> Change {
        Change {
            status,
            path: path.into(),
            old_mode: "100644".into(),
            new_mode: "100644".into(),
            old_oid: "1".repeat(40),
            new_oid: "2".repeat(40),
        }
    }

    fn known_set(origin: &str) -> ChangeSet {
        use crate::diff::Status;
        ChangeSet {
            origin: origin.into(),
            from: Some("a".repeat(40)),
            to: Some("b".repeat(40)),
            before: Some("c".repeat(40)),
            changes: Some(vec![
                change("src/new.rs", Status::Added),
                change("old.rs", Status::Modified),
            ]),
            note: None,
        }
    }

    fn with_changes(sets: Vec<ChangeSet>) -> App {
        let app = App::new(fixture());
        let label = app.sessions[0].label.clone();
        app.change_cache.borrow_mut().insert(label, Rc::new(sets));
        app.patch_cache.borrow_mut().insert(
            ("a".repeat(40), "b".repeat(40), "src/new.rs".into()),
            "diff --git a/src/new.rs b/src/new.rs\n@@ -0,0 +1 @@\n+hello\n".into(),
        );
        app
    }

    #[test]
    fn changes_open_to_files_and_patches() {
        let mut app = with_changes(vec![known_set("guard g1")]);
        let t = texts(&app);
        assert!(
            t[1].contains("Changes") && t[1].contains("2 files"),
            "{t:?}"
        );
        assert!(
            t[1].contains("+1 ~1 -0") && t[1].contains("guard g1"),
            "{t:?}"
        );
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        let t = texts(&app);
        assert!(
            t[2].contains("Whole working tree"),
            "guard scope is stated: {t:?}"
        );
        assert!(
            t[3].contains("A  src/new.rs") && t[4].contains("M  old.rs"),
            "{t:?}"
        );
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        let rows = app.rows();
        let patch: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == RowKind::Patch && r.file == 0)
            .collect();
        assert_eq!(patch.len(), 3);
        assert!(patch[2].text().contains("+hello"));
        assert_eq!(patch[2].line.spans[1].style.fg, Some(Color::Green));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Left));
        assert_eq!(
            app.current().unwrap().kind,
            RowKind::File,
            "Left on a patch returns to its file"
        );
        assert!(
            !app.rows()
                .iter()
                .any(|r| r.kind == RowKind::Patch && r.file == 0)
        );
        app.handle_key(key(KeyCode::Char('c')));
        assert!(app.open_sets.is_empty() && app.open_files.is_empty());
    }

    #[test]
    fn unknown_changes_explain_why_and_filters_hide_them() {
        let unknown = ChangeSet {
            origin: "none".into(),
            from: None,
            to: None,
            before: None,
            changes: None,
            note: Some("Not recorded: this session did not run under `saw-my-agent guard`.".into()),
        };
        let mut app = with_changes(vec![unknown]);
        let before = app.rows().len();
        assert!(texts(&app)[1].contains("Not recorded"));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.rows().len(), before, "nothing to open");
        app.handle_key(key(KeyCode::Char('m')));
        assert!(!app.rows().iter().any(|r| r.kind == RowKind::Changes));
    }

    #[test]
    fn refresh_keeps_open_changes_and_forgets_running_guards() {
        let mut app = with_changes(vec![known_set("guard g1")]);
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        let mut next = fixture();
        next.reverse();
        app.refresh(Ok(next));
        let r = app.current().unwrap();
        assert_eq!(
            (r.kind, r.file),
            (RowKind::File, 0),
            "selection follows the file"
        );
        assert!(app.rows().iter().any(|r| r.kind == RowKind::File));

        let label = app.sessions[r.session].label.clone();
        let mut running = known_set("guard g1");
        running.changes = None;
        running.note = Some(changes::STILL_RUNNING.into());
        app.change_cache
            .borrow_mut()
            .insert(label.clone(), Rc::new(vec![running]));
        app.refresh(Ok(app.sessions.clone()));
        assert!(
            !app.change_cache.borrow().contains_key(&label),
            "recomputed once the guard ends"
        );
    }

    #[test]
    fn subagent_calls_nest_under_the_agent_call_that_launched_them() {
        let call = |tool: &str, id: &str| Entry {
            tool: tool.into(),
            call_id: Some(id.into()),
            ok: Some(true),
            ts_ms: 1_700_000_000_000,
            input: serde_json::json!({}),
            ..Entry::default()
        };
        let sub = |tool: &str, id: &str, agent: &str| Entry {
            agent_id: Some(agent.into()),
            subagent: true,
            ..call(tool, id)
        };
        let launcher = |id: &str, agent: &str, how: &str| Entry {
            launched_agent: Some(agent.into()),
            launch: Some(how.into()),
            ..call("Agent", id)
        };
        let race_child = Entry {
            parent_call: Some("c9".into()),
            subagent: true,
            ..call("Edit", "c10")
        };
        let mut sessions = fixture();
        sessions[0].entries = vec![
            launcher("c1", "a1", "completed"),
            launcher("c2", "a2", "async_launched"),
            sub("Read", "c3", "a1"),
            sub("Glob", "c4", "a2"),
            sub("Grep", "c5", "a3"),
            sub("Write", "c6", "a1"),
            call("Agent", "c9"),
            race_child,
        ];
        let app = App::new(sessions);
        let t: Vec<String> = texts(&app)
            .iter()
            .filter(|l| l.contains('│'))
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        let tool = |i: usize| t[i].split('│').nth(3).unwrap().trim().to_owned();
        let shown: Vec<String> = (0..t.len()).map(tool).collect();
        assert_eq!(
            shown,
            [
                "Agent",
                "├ Read",
                "└ Write",
                "Agent",
                "└ Glob",
                "↳ Grep",
                "Agent",
                "└ Edit"
            ],
            "{t:?}"
        );
        assert!(t[3].contains("background"), "{t:?}");
        let detail = detail_lines(&app.sessions[0].entries[1], 80);
        assert!(
            detail.contains(&"launched: subagent a2 (background)".to_string()),
            "{detail:?}"
        );
    }

    #[test]
    fn unknown_ok_shows_question_mark() {
        let app = App::new(fixture());
        let t = texts(&app);
        let grep = t.iter().find(|l| l.contains("Grep")).unwrap();
        assert!(grep.contains(" ? "));
    }

    fn guard_session(label: &str) -> Session {
        Session {
            ended_ms: None,
            lifecycle: vec![],
            source: Source::Guard,
            label: label.into(),
            started_ms: 1_700_000_200_000,
            entries: vec![],
            unreadable_lines: 0,
        }
    }

    fn unknown_set(origin: &str, note: &str) -> ChangeSet {
        ChangeSet {
            origin: origin.into(),
            from: None,
            to: None,
            before: None,
            changes: None,
            note: Some(note.into()),
        }
    }

    /// V03-01: change rows of a session without calls carry `entry: 0`,
    /// which used to index an empty entry list on refresh.
    #[test]
    fn refresh_on_change_row_of_session_without_calls_does_not_panic() {
        let mut sessions = fixture();
        sessions.insert(0, guard_session("guard g1"));
        let mut app = App::new(sessions.clone());
        app.change_cache
            .borrow_mut()
            .insert("guard g1".into(), Rc::new(vec![known_set("guard g1")]));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.current().unwrap().kind, RowKind::Changes);
        let mut next = sessions;
        next[1]
            .entries
            .push(entry("Write", json!({"file_path": "c.rs"}), Some(true)));
        next.reverse();
        app.refresh(Ok(next));
        let r = app.current().unwrap();
        assert_eq!(r.kind, RowKind::Changes);
        assert_eq!(app.sessions[r.session].label, "guard g1");
    }

    /// V03-06: an unknown guard or race set is recomputed on every tick
    /// while shown, even if its session did not change.
    #[test]
    fn unknown_guard_sets_are_recomputed_each_tick() {
        let mut app = with_changes(vec![unknown_set("guard g1", "After snapshot not found.")]);
        app.refresh(Ok(app.sessions.clone()));
        assert!(!app.change_cache.borrow().contains_key("hook abc"));

        let none = unknown_set("none", "Not recorded.");
        app.change_cache
            .borrow_mut()
            .insert("hook abc".into(), Rc::new(vec![none]));
        app.refresh(Ok(app.sessions.clone()));
        assert!(
            app.change_cache.borrow().contains_key("hook abc"),
            "a session without a guard stays cached until it changes"
        );
    }

    /// V03-06: `refresh` builds rows on the old sessions after forgetting
    /// sets; that must not leave the old session's sets in the cache.
    #[test]
    fn refresh_does_not_recache_sets_of_the_old_session() {
        let t = crate::race::common::TempRepo::new();
        let mut app = App::new(fixture());
        app.repo = Some(Repo::open(t.path()).unwrap());
        assert_eq!(app.sets_for(0)[0].origin, "none");
        let mut next = fixture();
        next[0].entries[0].guard_id = Some("g1".into());
        app.refresh(Ok(next));
        assert_eq!(app.sets_for(0)[0].origin, "guard g1");
    }

    #[test]
    fn only_successful_patches_are_cached() {
        let t = crate::race::common::TempRepo::new();
        let mut app = App::new(fixture());
        app.repo = Some(Repo::open(t.path()).unwrap());
        let mut unknown = known_set("guard g1");
        unknown.from = None;
        let file = change("a.rs", crate::diff::Status::Modified);
        assert!(app.patch_for(&unknown, &file).contains("not known"));
        assert!(app.patch_cache.borrow().is_empty());
        assert_eq!(app.patch_errors.borrow().len(), 1);
        app.refresh(Ok(app.sessions.clone()));
        assert!(app.patch_errors.borrow().is_empty(), "retried after a tick");

        let mut sub = file.clone();
        sub.new_mode = "160000".into();
        assert!(
            app.patch_for(&known_set("guard g1"), &sub)
                .contains("Submodule")
        );
        assert_eq!(app.patch_cache.borrow().len(), 1);
    }

    fn agent_call(id: usize, parent: Option<usize>) -> Entry {
        Entry {
            tool: "Agent".into(),
            call_id: Some(format!("c{id}")),
            launched_agent: Some(format!("a{id}")),
            agent_id: parent.map(|p| format!("a{p}")),
            subagent: parent.is_some(),
            ok: Some(true),
            ts_ms: 1_700_000_000_000,
            input: json!({}),
            ..Entry::default()
        }
    }

    fn drawn_calls(app: &App) -> Vec<usize> {
        app.rows()
            .iter()
            .filter(|r| r.kind == RowKind::Entry && r.session == 0)
            .map(|r| r.entry)
            .collect()
    }

    /// V03-10: an ID cycle has no root, and calls below the depth cap had
    /// no row; both are now drawn flat after the tree.
    #[test]
    fn tree_never_hides_cycles_or_deep_chains() {
        let mut sessions = fixture();
        sessions[0].entries = vec![agent_call(0, Some(1)), agent_call(1, Some(0))];
        let app = App::new(sessions.clone());
        assert_eq!(drawn_calls(&app), [0, 1]);
        let t = texts(&app);
        assert!(
            t[1].contains("↳ Agent") && t[2].contains("└ Agent"),
            "{t:?}"
        );

        sessions[0].entries = (0..12).map(|k| agent_call(k, k.checked_sub(1))).collect();
        let app = App::new(sessions);
        assert_eq!(drawn_calls(&app), (0..12).collect::<Vec<_>>());
        let t = texts(&app);
        assert!(t[11].contains("↳ Agent"), "first call below the cap: {t:?}");
    }

    #[test]
    fn link_children_lists_children_in_order() {
        let entries = vec![
            agent_call(0, None),
            agent_call(1, Some(0)),
            agent_call(2, None),
            agent_call(3, Some(0)),
        ];
        let (parents, children) = link_children(&entries, &[0, 1, 2, 3]);
        assert_eq!(parents.get(&3), Some(&0));
        assert_eq!(children.get(&0), Some(&vec![1, 3]));
        assert!(!children.contains_key(&2));
    }

    #[test]
    fn refresh_keeps_the_selected_patch_line() {
        let mut app = with_changes(vec![known_set("guard g1")]);
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        for _ in 0..3 {
            app.handle_key(key(KeyCode::Down));
        }
        assert!(app.current().unwrap().text().contains("+hello"));
        let mut next = fixture();
        next.reverse();
        app.refresh(Ok(next));
        let r = app.current().unwrap();
        assert_eq!(r.kind, RowKind::Patch);
        assert!(r.text().contains("+hello"), "{:?}", r.text());
    }

    #[test]
    fn filter_on_a_change_row_selects_its_session() {
        let mut app = with_changes(vec![known_set("guard g1")]);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.current().unwrap().kind, RowKind::Changes);
        app.handle_key(key(KeyCode::Char('m')));
        let r = app.current().unwrap();
        assert_eq!((r.kind, r.session), (RowKind::Session, 0));
    }
}
