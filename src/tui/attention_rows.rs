//! The collapsible `Attention` block of a session, shown only when there is
//! something in it.

use std::collections::HashMap;
use std::rc::Rc;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::activity::Session;
use crate::attention::{self, Attention, Finding, Level, Packages};
use crate::changes::ChangeSet;
use crate::insights::one_line;

use super::insight_rows::{evidence_line, evidence_lines};
use super::text::{dim, fit, wrap};
use super::{App, NOTE_ROW, Row, RowKind};

/// Comparing manifests runs Git, so it is kept for as long as the change sets
/// stay the same; the rest is worked out again when the session grows.
pub(super) struct Cached {
    sets: Rc<Vec<ChangeSet>>,
    pub(super) packages: Rc<Packages>,
    found: Option<Rc<Attention>>,
}

pub(super) type AttentionCache = HashMap<String, Cached>;

/// The selected row, found again after a refresh.
pub(super) struct AttentionAnchor {
    kind: RowKind,
    label: String,
    /// Which finding; `None` for the header and the closing notes.
    key: Option<String>,
    /// How far into a run of lines the selection was.
    offset: usize,
}

/// The same finding as its text changes while the session grows.
fn key_of(f: &Finding) -> String {
    format!("{:?} {:?} {}", f.level, f.kind, f.about)
}

impl App {
    fn attention_for(&self, si: usize) -> Rc<Attention> {
        let sets = self.sets_for(si);
        let session = &self.sessions[si];
        let mut cache = self.attention_cache.borrow_mut();
        let known = cache
            .get_mut(&session.label)
            .filter(|c| Rc::ptr_eq(&c.sets, &sets) || c.sets == sets);
        let packages = match known {
            Some(cached) => {
                // Pointers compare faster on the next frame.
                cached.sets = Rc::clone(&sets);
                if let Some(found) = &cached.found {
                    return Rc::clone(found);
                }
                Rc::clone(&cached.packages)
            }
            None => {
                let compared = self
                    .repo
                    .as_ref()
                    .map(|repo| attention::compare_packages(repo, &sets));
                Rc::new(compared.unwrap_or_default())
            }
        };
        let found = Rc::new(attention::analyse(session, &sets, &packages, &self.root));
        cache.insert(
            session.label.clone(),
            Cached {
                sets,
                packages,
                found: Some(Rc::clone(&found)),
            },
        );
        found
    }

    /// Like `forget_insights`, but keeps the comparison of manifests.
    pub(super) fn forget_attention(&self, old: &[Session]) {
        let mut cache = self.attention_cache.borrow_mut();
        cache.retain(|label, _| self.sessions.iter().any(|s| &s.label == label));
        for (label, cached) in cache.iter_mut() {
            let before = old.iter().find(|s| &s.label == label);
            if before != self.sessions.iter().find(|s| &s.label == label) {
                cached.found = None;
            }
        }
    }

    pub(super) fn push_attention(&self, si: usize, width: usize, rows: &mut Vec<Row>) {
        let s = &self.sessions[si];
        let found = self.attention_for(si);
        if found.findings.is_empty() {
            return;
        }
        let open = self.open_attention.contains(&s.label);
        rows.push(row(si, RowKind::Attention, 0, header(&found, open)));
        if !open {
            return;
        }
        for (k, f) in found.findings.iter().enumerate() {
            let shown = self.open_findings.contains(&(s.label.clone(), key_of(f)));
            rows.push(row(si, RowKind::Finding, k, finding_line(f, shown, width)));
            if shown {
                let mut lines = evidence_lines(&f.text, &f.calls, &f.paths, &s.entries, width);
                // The lines above name files only when no call does.
                let named = f.calls.is_empty()
                    || lines.iter().any(|l| {
                        let text: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
                        f.paths.iter().all(|p| text.contains(p.as_str()))
                    });
                if !named {
                    let style = Style::default().fg(Color::Gray);
                    let paths = format!("in {}", one_line(&f.paths.join(", ")));
                    lines.push(evidence_line(&paths, style, width));
                }
                lines.extend(advice_lines(f, width));
                rows.extend(
                    lines
                        .into_iter()
                        .map(|l| row(si, RowKind::FindingLine, k, l)),
                );
            }
        }
        let notes = note_lines(&found.not_checked, width).into_iter();
        rows.extend(notes.map(|l| row(si, RowKind::FindingLine, NOTE_ROW, l)));
    }

    fn finding_key(&self, r: &Row) -> Option<String> {
        let found = self.attention_for(r.session);
        match r.kind {
            RowKind::Finding | RowKind::FindingLine => found.findings.get(r.set).map(key_of),
            _ => None,
        }
    }

    /// Enter, click and Right.
    pub(super) fn toggle_attention(&mut self, r: &Row, expand_only: bool) {
        let label = self.label(r.session);
        match (r.kind, self.finding_key(r)) {
            (RowKind::Attention, _) => {
                if !self.open_attention.insert(label.clone()) && !expand_only {
                    self.open_attention.remove(&label);
                }
            }
            (RowKind::Finding, Some(key)) => {
                let k = (label, key);
                if !self.open_findings.insert(k.clone()) && !expand_only {
                    self.open_findings.remove(&k);
                }
            }
            (RowKind::FindingLine, Some(_)) if !expand_only => self.collapse_attention(r),
            _ => {}
        }
    }

    /// Left: closes the row, or goes one level up if it is already closed.
    pub(super) fn collapse_attention(&mut self, r: &Row) {
        let label = self.label(r.session);
        let header = |x: &Row| x.kind == RowKind::Attention && x.session == r.session;
        match (r.kind, self.finding_key(r)) {
            (RowKind::Attention, _) => {
                if !self.open_attention.remove(&label) {
                    self.select_key(RowKind::Session, r.session, 0);
                }
            }
            (kind, Some(key)) => {
                let was_open = self.open_findings.remove(&(label, key));
                if kind == RowKind::FindingLine {
                    self.select_where(|x| {
                        x.kind == RowKind::Finding && x.session == r.session && x.set == r.set
                    });
                } else if !was_open {
                    self.select_where(header);
                }
            }
            (_, None) => {
                self.open_attention.remove(&label);
                self.select_where(header);
            }
        }
    }

    pub(super) fn attention_anchor(
        &self,
        selected: &Row,
        before: &[Row],
    ) -> Option<AttentionAnchor> {
        if !is_attention(selected) {
            return None;
        }
        let same_run = |r: &&Row| {
            selected.kind == RowKind::FindingLine
                && r.kind == selected.kind
                && r.session == selected.session
                && r.set == selected.set
        };
        Some(AttentionAnchor {
            kind: selected.kind,
            label: self.label(selected.session),
            key: self.finding_key(selected),
            offset: before.iter().rev().take_while(same_run).count(),
        })
    }

    /// Falls back to the header when the finding is gone.
    pub(super) fn restore_attention_selection(&mut self, anchor: AttentionAnchor) {
        let rows = self.rows();
        let in_session = |r: &Row| self.sessions[r.session].label == anchor.label;
        let same =
            |r: &Row| r.kind == anchor.kind && in_session(r) && self.finding_key(r) == anchor.key;
        let found = match rows.iter().position(same) {
            Some(first) => {
                let target = first + anchor.offset;
                let stays = rows.get(target).is_some_and(same);
                Some(if stays { target } else { first })
            }
            None => rows
                .iter()
                .position(|r| r.kind == RowKind::Attention && in_session(r)),
        };
        if let Some(i) = found {
            self.selected = i;
        }
    }
}

pub(super) fn is_attention(r: &Row) -> bool {
    matches!(
        r.kind,
        RowKind::Attention | RowKind::Finding | RowKind::FindingLine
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

fn colour(level: Level) -> Color {
    match level {
        Level::Check => Color::LightRed,
        Level::Note => Color::Yellow,
    }
}

fn header(found: &Attention, open: bool) -> Line<'static> {
    // Findings are sorted, so the first one has the highest level.
    let level = found.findings.first().map_or(Level::Note, |f| f.level);
    let bold = Style::default()
        .fg(colour(level))
        .add_modifier(Modifier::BOLD);
    Line::from(vec![
        Span::styled(
            format!("  {} Attention  ", if open { "▾" } else { "▸" }),
            bold,
        ),
        Span::styled(
            attention::summary(found),
            Style::default().fg(colour(level)),
        ),
    ])
}

fn finding_line(f: &Finding, shown: bool, width: usize) -> Line<'static> {
    let mark = match f.level {
        Level::Check => "!",
        Level::Note => "·",
    };
    let marker = format!("    {} {mark} ", if shown { "▾" } else { "▸" });
    let room = width.saturating_sub(Line::raw(marker.as_str()).width());
    Line::from(vec![
        Span::styled(marker, Style::default().fg(colour(f.level))),
        Span::raw(fit(&one_line(&f.text), room).trim_end().to_owned()),
    ])
}

fn advice_lines(f: &Finding, width: usize) -> Vec<Line<'static>> {
    let room = width.saturating_sub(super::insight_rows::EVIDENCE_INDENT.chars().count());
    let mut wrapped = Vec::new();
    wrap(&format!("→ {}", f.advice), room, &mut wrapped);
    let style = Style::default().fg(Color::White);
    wrapped
        .iter()
        .map(|l| evidence_line(l, style, width))
        .collect()
}

fn note_lines(notes: &[String], width: usize) -> Vec<Line<'static>> {
    let mut wrapped = Vec::new();
    for note in notes {
        wrap(&one_line(note), width.saturating_sub(6), &mut wrapped);
    }
    let lines = wrapped.into_iter();
    let mut out: Vec<Line<'static>> = lines
        .map(|l| Line::from(Span::styled(format!("      {l}"), dim())))
        .collect();
    out.push(Line::default());
    out
}
