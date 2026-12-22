//! The collapsible `Insights` block of a session: its rows, cache, open
//! state and selection across refreshes.

use std::collections::HashMap;
use std::rc::Rc;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::activity::{Entry, Session, describe};
use crate::changes::ChangeSet;
use crate::insights::{self, FileStat, Insights, Observation, ObservationKind, ToolStat};

use super::text::{clean, clock, dim, display_tool, fit, fmt_duration, wrap};
use super::{App, Row, RowKind};

/// Calls (and, separately, paths) listed under one opened observation.
const EVIDENCE: usize = 20;
const TOP_TOOLS: usize = 8;
const TOP_FILES: usize = 10;
const EVIDENCE_INDENT: &str = "      │ ";

/// Per session label. The change sets the result was computed from are kept
/// with it, so recomputed sets that differ invalidate it.
pub(super) type InsightCache = HashMap<String, (Rc<Vec<ChangeSet>>, Rc<Insights>)>;

/// The selected insight row, found again after a refresh.
pub(super) struct InsightAnchor {
    kind: RowKind,
    label: String,
    /// Which observation, for observation and evidence rows.
    key: Option<String>,
    /// How far into an evidence block or the static lines the selection was.
    offset: usize,
}

impl App {
    fn insights_for(&self, si: usize) -> Rc<Insights> {
        let sets = self.sets_for(si);
        let session = &self.sessions[si];
        // Pointer first: comparing large change sets on every frame is slow.
        if let Some((from, found)) = self.insight_cache.borrow_mut().get_mut(&session.label)
            && (Rc::ptr_eq(from, &sets) || *from == sets)
        {
            *from = sets;
            return Rc::clone(found);
        }
        let found = Rc::new(insights::analyse(session, &sets, &self.root));
        self.insight_cache
            .borrow_mut()
            .insert(session.label.clone(), (sets, Rc::clone(&found)));
        found
    }

    /// Drops the results of sessions that differ from `old`. Call right
    /// after the new sessions are swapped in.
    pub(super) fn forget_insights(&self, old: &[Session]) {
        self.insight_cache.borrow_mut().retain(|label, _| {
            let before = old.iter().find(|s| &s.label == label);
            before == self.sessions.iter().find(|s| &s.label == label)
        });
    }

    /// Observation indices shift as a session grows, so open state and
    /// selection are keyed by what each observation is about.
    fn observation_keys(&self, si: usize, k: usize) -> Vec<String> {
        let found = self.insights_for(si);
        let entries = &self.sessions[si].entries;
        let o = found.observations.get(k);
        o.map_or_else(Vec::new, |o| keys_of(o, entries))
    }

    /// Returns whether it was open.
    fn close_evidence(&mut self, label: &str, keys: &[String]) -> bool {
        let before = self.open_evidence.len();
        self.open_evidence
            .retain(|(l, key)| l != label || !keys.contains(key));
        self.open_evidence.len() < before
    }

    pub(super) fn push_insights(&self, si: usize, width: usize, rows: &mut Vec<Row>) {
        let s = &self.sessions[si];
        let changed = self
            .sets_for(si)
            .iter()
            .any(|set| set.changes.as_ref().is_some_and(|c| !c.is_empty()));
        if s.entries.is_empty() && !changed {
            return;
        }
        let found = self.insights_for(si);
        let open = self.open_insights.contains(&s.label);
        rows.push(row(si, RowKind::Insights, 0, header(&found, open)));
        if !open {
            return;
        }
        for (k, o) in found.observations.iter().enumerate() {
            let shown = !self.open_evidence.is_empty()
                && keys_of(o, &s.entries)
                    .into_iter()
                    .any(|key| self.open_evidence.contains(&(s.label.clone(), key)));
            rows.push(row(si, RowKind::Observation, k, observation_line(o, shown)));
            if shown {
                rows.extend(
                    evidence_lines(o, &s.entries, width)
                        .into_iter()
                        .map(|line| row(si, RowKind::Evidence, k, line)),
                );
            }
        }
        rows.extend(
            static_lines(&found, width)
                .into_iter()
                .map(|line| row(si, RowKind::InsightLine, 0, line)),
        );
    }

    /// Enter, click and Right on an insight row.
    pub(super) fn toggle_insight(&mut self, r: &Row, expand_only: bool) {
        let label = self.label(r.session);
        match r.kind {
            RowKind::Insights => {
                if !self.open_insights.insert(label.clone()) && !expand_only {
                    self.open_insights.remove(&label);
                }
            }
            RowKind::Observation => {
                let keys = self.observation_keys(r.session, r.set);
                let was_open = self.close_evidence(&label, &keys);
                if let Some(first) = keys.into_iter().next()
                    && (!was_open || expand_only)
                {
                    self.open_evidence.insert((label, first));
                }
            }
            RowKind::Evidence if !expand_only => self.collapse_insight(r),
            _ => {}
        }
    }

    /// Left: closes the row, or goes one level up if it is already closed.
    pub(super) fn collapse_insight(&mut self, r: &Row) {
        let label = self.label(r.session);
        let header = |x: &Row| x.kind == RowKind::Insights && x.session == r.session;
        match r.kind {
            RowKind::Insights => {
                if !self.open_insights.remove(&label) {
                    self.select_key(RowKind::Session, r.session, 0);
                }
            }
            RowKind::Observation | RowKind::Evidence => {
                let keys = self.observation_keys(r.session, r.set);
                let was_open = self.close_evidence(&label, &keys);
                if r.kind == RowKind::Evidence {
                    self.select_where(|x| {
                        x.kind == RowKind::Observation && x.session == r.session && x.set == r.set
                    });
                } else if !was_open {
                    self.select_where(header);
                }
            }
            RowKind::InsightLine => {
                self.open_insights.remove(&label);
                self.select_where(header);
            }
            _ => {}
        }
    }

    pub(super) fn insight_anchor(&self, selected: &Row, before: &[Row]) -> Option<InsightAnchor> {
        if !is_insight(selected) {
            return None;
        }
        let offset = match selected.kind {
            RowKind::Evidence | RowKind::InsightLine => before
                .iter()
                .rev()
                .take_while(|r| {
                    r.kind == selected.kind
                        && r.session == selected.session
                        && r.set == selected.set
                })
                .count(),
            _ => 0,
        };
        Some(InsightAnchor {
            kind: selected.kind,
            label: self.label(selected.session),
            key: self.row_keys(selected).into_iter().next(),
            offset,
        })
    }

    fn row_keys(&self, r: &Row) -> Vec<String> {
        match r.kind {
            RowKind::Observation | RowKind::Evidence => self.observation_keys(r.session, r.set),
            _ => Vec::new(),
        }
    }

    /// Falls back to the `Insights` header when the row is gone.
    pub(super) fn restore_insight_selection(&mut self, anchor: InsightAnchor) {
        let rows = self.rows();
        let in_session = |r: &Row| self.sessions[r.session].label == anchor.label;
        let same = |r: &Row| {
            r.kind == anchor.kind
                && in_session(r)
                && anchor
                    .key
                    .as_ref()
                    .is_none_or(|key| self.row_keys(r).contains(key))
        };
        let found = match rows.iter().position(same) {
            Some(first) => {
                let target = first + anchor.offset;
                Some(if rows.get(target).is_some_and(same) {
                    target
                } else {
                    first
                })
            }
            None => rows
                .iter()
                .position(|r| r.kind == RowKind::Insights && in_session(r)),
        };
        if let Some(i) = found {
            self.selected = i;
        }
    }
}

pub(super) fn is_insight(r: &Row) -> bool {
    matches!(
        r.kind,
        RowKind::Insights | RowKind::Observation | RowKind::Evidence | RowKind::InsightLine
    )
}

fn row(session: usize, kind: RowKind, set: usize, line: Line<'static>) -> Row {
    Row {
        kind,
        session,
        entry: 0,
        set,
        file: 0,
        line,
    }
}

/// Names for an observation that survive the session growing: its path for
/// file-based kinds, any of its calls for call-based ones (a streak can gain
/// an earlier call when a parallel one fails late). There is only one
/// `ChangedWithoutEdit`. Never empty.
fn keys_of(o: &Observation, entries: &[Entry]) -> Vec<String> {
    let key = |about: &str| format!("{:?} {about}", o.kind);
    match o.kind {
        ObservationKind::ChangedWithoutEdit => vec![key("")],
        ObservationKind::Repeated | ObservationKind::FailureStreak => o
            .calls
            .iter()
            .filter_map(|&i| entries.get(i))
            .map(|e| match &e.call_id {
                Some(id) => key(id),
                None => key(&format!("{} {} {}", e.ts_ms, e.tool, e.input)),
            })
            .collect(),
        _ => vec![key(o.paths.first().map_or("", String::as_str))],
    }
}

/// Sanitized and on one line.
fn one_line(text: &str) -> String {
    clean(text).replace('\n', " ")
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

fn call_counts(found: &Insights) -> String {
    match (found.calls, found.with_input) {
        (Some(calls), Some(input)) => format!("{} ({input} with input)", plural(calls, "call")),
        _ => "calls not loaded".into(),
    }
}

fn header(found: &Insights, open: bool) -> Line<'static> {
    let review = match found.observations.len() {
        0 => Span::styled("nothing to review", dim()),
        n => Span::styled(format!("{n} to review"), Style::default().fg(Color::Yellow)),
    };
    Line::from(vec![
        Span::styled(
            format!("  {} Insights  ", if open { "▾" } else { "▸" }),
            Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD),
        ),
        review,
        Span::styled(format!(" · {}", call_counts(found)), dim()),
    ])
}

fn observation_line(o: &Observation, shown: bool) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("    {} ", if shown { "▾" } else { "▸" }),
            Style::default().fg(Color::Yellow),
        ),
        Span::raw(one_line(&o.text)),
    ])
}

fn evidence_line(text: &str, style: Style, width: usize) -> Line<'static> {
    let room = width.saturating_sub(Line::raw(EVIDENCE_INDENT).width());
    Line::from(vec![
        Span::styled(EVIDENCE_INDENT, Style::default().fg(Color::Cyan)),
        Span::styled(fit(text, room).trim_end().to_owned(), style),
    ])
}

/// The calls and paths one observation rests on.
fn evidence_lines(o: &Observation, entries: &[Entry], width: usize) -> Vec<Line<'static>> {
    let gray = Style::default().fg(Color::Gray);
    let mut out = Vec::new();
    // The observation row cuts long text off, so repeat it in full here.
    let text = one_line(&o.text);
    let room = width.saturating_sub(Line::raw(EVIDENCE_INDENT).width());
    if Line::raw(text.as_str()).width() + 6 > width {
        let mut wrapped = Vec::new();
        wrap(&text, room, &mut wrapped);
        out.extend(wrapped.iter().map(|l| evidence_line(l, gray, width)));
    }
    let more = |out: &mut Vec<Line<'static>>, total: usize, word: &str| {
        if total > EVIDENCE {
            let text = format!("… {} more {word}", total - EVIDENCE);
            out.push(evidence_line(&text, dim(), width));
        }
    };
    for e in o
        .calls
        .iter()
        .take(EVIDENCE)
        .filter_map(|&i| entries.get(i))
    {
        let time = if e.ts_ms == 0 {
            "--:--:--".into()
        } else {
            clock(e.ts_ms)
        };
        let text = format!(
            "{time} {} {}",
            display_tool(&e.tool),
            one_line(&describe(e))
        );
        out.push(evidence_line(&text, gray, width));
    }
    more(&mut out, o.calls.len(), "calls");
    for path in o.paths.iter().take(EVIDENCE) {
        out.push(evidence_line(&one_line(path), gray, width));
    }
    more(&mut out, o.paths.len(), "paths");
    out
}

fn heading(title: &str) -> Line<'static> {
    Line::from(Span::styled(
        format!("    {title}"),
        Style::default().add_modifier(Modifier::BOLD),
    ))
}

/// A table line. Cut with `…` so a narrow screen never shows a shortened
/// number as if it were whole.
fn plain(text: String, width: usize) -> Line<'static> {
    let room = width.saturating_sub(6);
    Line::from(Span::styled(
        format!("      {}", fit(&text, room).trim_end()),
        Style::default().fg(Color::Gray),
    ))
}

fn push_more(out: &mut Vec<Line<'static>>, total: usize, shown: usize, width: usize) {
    if total > shown {
        out.push(plain(format!("… and {} more", total - shown), width));
    }
}

/// Tool, server and file tables and the notes.
fn static_lines(found: &Insights, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    push_stats(&mut out, "Tools", &found.tools, TOP_TOOLS, width);
    let all = found.servers.len();
    push_stats(&mut out, "MCP servers", &found.servers, all, width);
    if !found.files.is_empty() {
        out.push(heading("Files"));
        out.extend(
            found
                .files
                .iter()
                .take(TOP_FILES)
                .map(|f| file_line(f, width)),
        );
        push_more(&mut out, found.files.len(), TOP_FILES, width);
    }
    if !found.notes.is_empty() {
        out.push(heading("Notes"));
        let mut wrapped = Vec::new();
        for note in &found.notes {
            wrap(&one_line(note), width.saturating_sub(6), &mut wrapped);
        }
        out.extend(
            wrapped
                .into_iter()
                .map(|l| Line::from(Span::styled(format!("      {l}"), dim()))),
        );
    }
    out
}

fn push_stats(
    out: &mut Vec<Line<'static>>,
    title: &str,
    stats: &[ToolStat],
    top: usize,
    width: usize,
) {
    if stats.is_empty() {
        return;
    }
    out.push(heading(title));
    let name_width = (width / 5).clamp(8, 20);
    // An unknown duration is a dash, never zero.
    let time = |ms: Option<u64>| ms.map_or_else(|| "—".to_owned(), fmt_duration);
    for s in stats.iter().take(top) {
        let text = format!(
            "{} {}  {} failed  {} unknown  total {}  median {}",
            fit(&display_tool(&s.name), name_width),
            plural(s.calls, "call"),
            s.failed,
            s.unknown,
            time(s.total_ms),
            time(s.median_ms),
        );
        out.push(plain(text, width));
    }
    push_more(out, stats.len(), top, width);
}

fn file_line(f: &FileStat, width: usize) -> Line<'static> {
    let text = format!(
        "{}  {}  {}  {}",
        plural(f.reads, "read"),
        plural(f.edits, "edit"),
        f.changed.unwrap_or('—'),
        one_line(&f.path)
    );
    plain(text, width)
}
