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
}
