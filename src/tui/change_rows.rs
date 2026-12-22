//! Change-set, file and patch rows, with their on-demand Git caches.

use std::rc::Rc;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::activity::Source;
use crate::changes::{self, ChangeSet};
use crate::diff::Change;
use crate::error::sanitize_diagnostic;

use super::text::{clean, dim, fit};
use super::{App, NOTE_ROW, Row, RowKind};

/// Patch lines shown inline per file; the rest is in `--text --changes --expand`.
const MAX_PATCH_ROWS: usize = 2000;

impl App {
    /// `Rc` so `rows()`, which runs on every key and frame, shares the
    /// cached sets instead of deep-cloning them.
    pub(super) fn sets_for(&self, si: usize) -> Rc<Vec<ChangeSet>> {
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
    pub(super) fn patch_for(&self, set: &ChangeSet, change: &Change) -> Rc<str> {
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

    pub(super) fn push_changes(&self, si: usize, width: usize, rows: &mut Vec<Row>) {
        let label = &self.sessions[si].label;
        for (k, set) in self.sets_for(si).iter().enumerate() {
            let open = self.open_sets.contains(&(label.clone(), k));
            rows.push(change_row(
                si,
                RowKind::Changes,
                k,
                0,
                set_header(set, open),
            ));
            let (true, Some(list)) = (open, &set.changes) else {
                continue;
            };
            if set.origin.starts_with("guard ") {
                rows.push(change_row(si, RowKind::Patch, k, NOTE_ROW, guard_note()));
            }
            self.push_files(si, k, set, list, width, rows);
        }
    }

    /// The file rows of one opened change set, each with its patch if shown.
    fn push_files(
        &self,
        si: usize,
        k: usize,
        set: &ChangeSet,
        list: &[Change],
        width: usize,
        rows: &mut Vec<Row>,
    ) {
        let label = &self.sessions[si].label;
        for (f, change) in list.iter().enumerate() {
            let shown = self.open_files.contains(&(label.clone(), k, f));
            let line = file_line(change, shown);
            rows.push(change_row(si, RowKind::File, k, f, line));
            if !shown {
                continue;
            }
            let patch = self.patch_for(set, change);
            rows.extend(
                patch_lines(&patch, width, label)
                    .into_iter()
                    .map(|line| change_row(si, RowKind::Patch, k, f, line)),
            );
        }
    }
}

fn change_row(session: usize, kind: RowKind, set: usize, file: usize, line: Line<'static>) -> Row {
    Row {
        kind,
        session,
        entry: 0,
        set,
        file,
        line,
    }
}

fn cyan() -> Style {
    Style::default().fg(Color::LightCyan)
}

/// Header of one change set: file counts, or why they are not shown.
fn set_header(set: &ChangeSet, open: bool) -> Line<'static> {
    let origin = Span::styled(format!("  {}", clean(&set.origin)), dim());
    match &set.changes {
        Some(list) if !list.is_empty() => counts_header(list, open, origin),
        Some(_) => Line::from(vec![
            Span::styled("  · Changes", cyan()),
            Span::raw("  no files changed"),
            origin,
        ]),
        None => Line::from(vec![
            Span::styled("  · Changes", cyan()),
            Span::styled(
                format!("  {}", clean(set.note.as_deref().unwrap_or("not known"))),
                Style::default().fg(Color::Yellow),
            ),
        ]),
    }
}

fn counts_header(list: &[Change], open: bool, origin: Span<'static>) -> Line<'static> {
    let c = crate::diff::counts(list);
    Line::from(vec![
        Span::styled(
            format!("  {} Changes", if open { "▾" } else { "▸" }),
            cyan().add_modifier(Modifier::BOLD),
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

fn guard_note() -> Line<'static> {
    Line::from(Span::styled(
        "      Whole working tree during the guarded command, not only the agent's edits.",
        dim(),
    ))
}

fn file_line(change: &Change, shown: bool) -> Line<'static> {
    let letter = change.letter();
    let color = match letter {
        'A' => Color::Green,
        'D' => Color::LightRed,
        _ => Color::Yellow,
    };
    Line::from(vec![
        Span::styled(format!("    {} ", if shown { "▾" } else { "▸" }), cyan()),
        Span::styled(
            letter.to_string(),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!("  {}", clean(&change.path))),
    ])
}

fn patch_line_style(text: &str) -> Style {
    match changes::patch_line_color(text) {
        Some(crate::style::GREEN) => Style::default().fg(Color::Green),
        Some(crate::style::RED) => Style::default().fg(Color::LightRed),
        Some(crate::style::CYAN) => Style::default().fg(Color::Cyan),
        Some(_) => Style::default().add_modifier(Modifier::BOLD),
        None => Style::default().fg(Color::Gray),
    }
}

/// The inline patch, cut at `MAX_PATCH_ROWS` with a hint for the rest.
fn patch_lines(patch: &str, width: usize, label: &str) -> Vec<Line<'static>> {
    let mut lines = patch.lines();
    let mut out: Vec<Line<'static>> = lines
        .by_ref()
        .take(MAX_PATCH_ROWS)
        .map(|text| {
            let shown_text = fit(text, width.saturating_sub(10));
            Line::from(vec![
                Span::styled("      │ ", Style::default().fg(Color::Cyan)),
                Span::styled(shown_text.trim_end().to_owned(), patch_line_style(text)),
            ])
        })
        .collect();
    let rest = lines.count();
    if rest > 0 {
        out.push(Line::from(Span::styled(
            format!(
                "      … {} more lines: saw-my-agent activity \"{}\" --text --changes --expand",
                rest,
                clean(label)
            ),
            Style::default().fg(Color::Yellow),
        )));
    }
    out
}
