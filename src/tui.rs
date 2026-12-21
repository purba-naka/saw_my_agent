//! Interactive activity browser: sessions -> calls -> detail lines.
//!
//! `App` holds all state and is pure apart from `draw`; `run` is a thin loop
//! (read event -> `App::handle_key` -> draw) so the logic is testable with
//! `TestBackend` and no real terminal.

use std::cell::Cell;
use std::collections::HashSet;
use std::io::{self, Stdout};
use std::sync::Arc;
use std::time::Duration;

use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};
use ratatui::{Frame, Terminal};

use crate::activity::{Entry, Session, describe, is_mcp, mcp_server, summary};
use crate::error::{Error, Result, sanitize_diagnostic};
use crate::timefmt::utc;

const HELP: &str = "↑↓/jk move  Enter/Space toggle  ←/h back  e/c expand/collapse all  / filter  m MCP  f failed  q quit";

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
}

/// One visible line of the flattened tree.
#[derive(Debug, Clone)]
pub struct Row {
    pub kind: RowKind,
    pub session: usize,
    /// Index into the session's entries (unused for session rows).
    pub entry: usize,
    pub line: Line<'static>,
}

impl Row {
    pub fn text(&self) -> String {
        self.line.spans.iter().map(|s| s.content.as_ref()).collect()
    }
}

pub struct App {
    sessions: Vec<Session>,
    open_sessions: HashSet<usize>,
    open_entries: HashSet<(usize, usize)>,
    selected: usize,
    filter: String,
    filtering: bool,
    mcp_only: bool,
    failed_only: bool,
    page: usize,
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
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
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

fn wrap(text: &str, width: usize, out: &mut Vec<String>) {
    let width = width.max(10);
    for raw in text.split('\n') {
        let chars: Vec<char> = raw.chars().collect();
        if chars.is_empty() {
            out.push(String::new());
        }
        for chunk in chars.chunks(width) {
            out.push(chunk.iter().collect());
        }
    }
}

fn detail_lines(e: &Entry, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let status = match e.ok {
        Some(true) => "ok",
        Some(false) => "failed",
        None => "unknown",
    };
    let mut head = vec![
        format!("tool: {}", display_tool(&e.tool)),
        format!("full name: {}", clean(&e.tool)),
        format!("status: {status}"),
        format!(
            "duration: {}",
            e.duration_ms.map_or("unknown".to_string(), fmt_duration)
        ),
        format!("time: {}", utc(e.ts_ms / 1000)),
        format!("subagent: {}", if e.subagent { "yes" } else { "no" }),
    ];
    if let Some(err) = &e.error {
        head.push(format!("error: {}", clean(err)));
    }
    for l in head {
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
    let pretty = serde_json::to_string_pretty(&e.input).unwrap_or_default();
    for l in pretty.lines() {
        wrap(&clean(l), width, &mut out);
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
            page: 10,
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
        if self.failed_only && e.ok != Some(false) {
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
            let shown: Vec<Entry> = vis.iter().map(|&i| s.entries[i].clone()).collect();
            let failed = shown.iter().filter(|e| e.ok == Some(false)).count();
            let mcp = shown.iter().filter(|e| is_mcp(&e.tool)).count();
            let top: Vec<String> = summary(&shown)
                .into_iter()
                .take(4)
                .map(|(t, n)| format!("{}×{n}", display_tool(&t)))
                .collect();
            let mut spans = vec![
                Span::styled(
                    format!("{} {}", if open { "▾" } else { "▸" }, clean(&s.label)),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  {}", utc(s.started_ms / 1000)), dim()),
                Span::raw(format!("  {} calls  {}", shown.len(), top.join(" "))),
            ];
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
                line: Line::from(spans),
            });
            if !open {
                continue;
            }
            for &ei in &vis {
                let e = &s.entries[ei];
                let (mark, color) = match e.ok {
                    Some(true) => ("✓", Color::Green),
                    Some(false) => ("✗", Color::Red),
                    None => ("?", Color::Yellow),
                };
                let tool_style = if is_mcp(&e.tool) {
                    Style::default().fg(Color::Cyan)
                } else {
                    Style::default()
                };
                let mut spans = vec![
                    Span::raw("    "),
                    Span::styled(clock(e.ts_ms), dim()),
                    Span::styled(format!(" {mark} "), Style::default().fg(color)),
                ];
                if e.subagent {
                    spans.push(Span::raw("↳ "));
                }
                spans.push(Span::styled(display_tool(&e.tool), tool_style));
                spans.push(Span::raw(format!(" {}", describe(e))));
                if let Some(d) = e.duration_ms {
                    spans.push(Span::styled(format!("  {}", fmt_duration(d)), dim()));
                }
                rows.push(Row {
                    kind: RowKind::Entry,
                    session: si,
                    entry: ei,
                    line: Line::from(spans),
                });
                if self.open_entries.contains(&(si, ei)) {
                    for l in detail_lines(e, width.saturating_sub(10)) {
                        rows.push(Row {
                            kind: RowKind::Detail,
                            session: si,
                            entry: ei,
                            line: Line::from(Span::styled(format!("        {l}"), dim())),
                        });
                    }
                }
            }
        }
        rows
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

    fn refilter(&mut self) {
        match self.current() {
            Some(r) => {
                let kind = if r.kind == RowKind::Detail {
                    RowKind::Entry
                } else {
                    r.kind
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
        }
        self.clamp();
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
                    self.filter.clear();
                    self.refilter();
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.refilter();
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter.push(c);
                    self.refilter();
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
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(self.page),
            KeyCode::PageDown => self.selected = (self.selected + self.page).min(last),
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
            }
            KeyCode::Char('/') => self.filtering = true,
            KeyCode::Char('m') => {
                self.mcp_only = !self.mcp_only;
                self.refilter();
            }
            KeyCode::Char('f') => {
                self.failed_only = !self.failed_only;
                self.refilter();
            }
            _ => {}
        }
        self.clamp();
        Action::None
    }

    fn header(&self) -> Line<'static> {
        let calls: usize = self.sessions.iter().map(|s| s.entries.len()).sum();
        let all = || self.sessions.iter().flat_map(|s| s.entries.iter());
        let failed = all().filter(|e| e.ok == Some(false)).count();
        let mcp = all().filter(|e| is_mcp(&e.tool)).count();
        let mut spans = vec![Span::styled(
            format!(
                "saw-my-agent activity  {} sessions  {calls} calls  {failed} failed  {mcp} MCP",
                self.sessions.len()
            ),
            Style::default().add_modifier(Modifier::BOLD),
        )];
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
        if !flags.is_empty() {
            spans.push(Span::styled(
                format!("  {}", flags.join(" ")),
                Style::default().fg(Color::Yellow),
            ));
        }
        Line::from(spans)
    }

    pub fn draw(&self, frame: &mut Frame) {
        let [head, body, foot] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        self.width.set(body.width as usize);
        frame.render_widget(Paragraph::new(self.header()), head);
        frame.render_widget(Paragraph::new(Span::styled(HELP, dim())), foot);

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
        let items: Vec<ListItem> = rows.iter().map(|r| ListItem::new(r.line.clone())).collect();
        let list =
            List::new(items).highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default().with_offset(self.offset.get());
        state.select(Some(self.selected.min(rows.len() - 1)));
        frame.render_stateful_widget(list, body, &mut state);
        self.offset.set(state.offset());
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<TerminalGuard> {
        enable_raw_mode()?;
        if let Err(e) = execute!(io::stdout(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(e);
        }
        Ok(TerminalGuard)
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen);
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn event_loop(app: &mut App, terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> io::Result<()> {
    loop {
        terminal.draw(|f| app.draw(f))?;
        if !event::poll(Duration::from_millis(200))? {
            continue;
        }
        // Resize and other events just fall through to a redraw.
        if let Event::Key(k) = event::read()?
            && k.kind == KeyEventKind::Press
            && app.handle_key(k) == Action::Quit
        {
            return Ok(());
        }
    }
}

pub fn run(sessions: Vec<Session>) -> Result<()> {
    let mut app = App::new(sessions);
    let prev = Arc::new(std::panic::take_hook());
    let for_hook = Arc::clone(&prev);
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        for_hook(info);
    }));
    let result = (|| {
        let _guard =
            TerminalGuard::enter().map_err(|e| Error::io("starting the terminal UI", e))?;
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))
            .map_err(|e| Error::io("starting the terminal UI", e))?;
        event_loop(&mut app, &mut terminal).map_err(|e| Error::io("terminal UI", e))
    })();
    let _ = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| prev(info)));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::Source;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;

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
        }
    }

    fn fixture() -> Vec<Session> {
        let mut bad = entry("Bash", json!({"command": "cargo test"}), Some(false));
        bad.error = Some("boom \u{1b}[31mred".into());
        vec![
            Session {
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
        assert!(t[1].contains("github›create_issue"));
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
        assert!(all.contains("\"command\": \"cargo test\""));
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
    fn unknown_ok_shows_question_mark() {
        let app = App::new(fixture());
        let t = texts(&app);
        let grep = t
            .iter()
            .find(|l| l.starts_with("    ") && l.contains("Grep"))
            .unwrap();
        assert!(grep.contains(" ? "));
    }
}
