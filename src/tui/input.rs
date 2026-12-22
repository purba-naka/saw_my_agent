//! Selection, expanding and collapsing, and key and mouse handling.

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

use super::{Action, App, NOTE_ROW, Row, RowKind};

impl App {
    /// Moves the selection to the first row matching `want`, if any.
    pub(super) fn select_where(&mut self, want: impl Fn(&Row) -> bool) {
        if let Some(i) = self.rows().iter().position(want) {
            self.selected = i;
        }
    }

    pub(super) fn label(&self, si: usize) -> String {
        self.sessions[si].label.clone()
    }

    pub(super) fn clamp(&mut self) {
        let n = self.rows().len();
        self.selected = self.selected.min(n.saturating_sub(1));
    }

    pub(super) fn current(&self) -> Option<Row> {
        self.rows().into_iter().nth(self.selected)
    }

    /// Re-select the row for a session/entry after the tree changed.
    pub(super) fn select_key(&mut self, kind: RowKind, si: usize, ei: usize) {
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
                // Filters hide change and insight rows, so those fall back
                // to their session.
                let kind = match r.kind {
                    RowKind::Detail => RowKind::Entry,
                    RowKind::Changes
                    | RowKind::File
                    | RowKind::Patch
                    | RowKind::Attention
                    | RowKind::Finding
                    | RowKind::FindingLine
                    | RowKind::Insights
                    | RowKind::Observation
                    | RowKind::Evidence
                    | RowKind::InsightLine => RowKind::Session,
                    other => other,
                };
                self.select_key(kind, r.session, r.entry);
            }
            None => self.selected = 0,
        }
        self.clamp();
    }

    pub(super) fn toggle(&mut self, expand_only: bool) {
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
            RowKind::Insights | RowKind::Observation | RowKind::Evidence | RowKind::InsightLine => {
                self.toggle_insight(&r, expand_only)
            }
            RowKind::Attention | RowKind::Finding | RowKind::FindingLine => {
                self.toggle_attention(&r, expand_only)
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
            RowKind::Insights | RowKind::Observation | RowKind::Evidence | RowKind::InsightLine => {
                self.collapse_insight(&r)
            }
            RowKind::Attention | RowKind::Finding | RowKind::FindingLine => {
                self.collapse_attention(&r)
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
                self.open_attention.clear();
                self.open_findings.clear();
                self.open_insights.clear();
                self.open_evidence.clear();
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

    pub(super) fn mouse(&mut self, mouse: MouseEvent) {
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
}
