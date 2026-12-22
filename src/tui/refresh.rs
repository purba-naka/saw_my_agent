//! Live reload: swaps in new sessions while keeping selection and open rows.

use std::collections::HashMap;

use crate::activity::{Session, Source};
use crate::changes::{self, ChangeSet};
use crate::error::Result;

use super::attention_rows::AttentionAnchor;
use super::insight_rows::InsightAnchor;
use super::{App, Row, RowKind};

/// The selected change, file or patch row, by label so it can be found again
/// after sessions move in the list.
struct ChangeAnchor {
    kind: RowKind,
    label: String,
    set: usize,
    file: usize,
    /// How far into a patch the selection was.
    patch_offset: usize,
}

/// Selected session or call row, as `(kind, session, entry)` in new indices.
type CallAnchor = (RowKind, usize, usize);

/// What was selected, to be found again after the rows changed.
struct Anchors {
    change: Option<ChangeAnchor>,
    insight: Option<InsightAnchor>,
    attention: Option<AttentionAnchor>,
    call: Option<CallAnchor>,
    /// How far into a detail block the selection was, so it stays on the same
    /// line instead of jumping to the first one.
    detail_offset: usize,
}

/// Session label to index in the new list.
type Positions<'a> = HashMap<&'a String, usize>;

impl App {
    pub(super) fn refresh(&mut self, next: Result<Vec<Session>>) {
        self.stale = next.is_err();
        let Ok(next) = next else { return };
        self.patch_errors.borrow_mut().clear();
        // Taken before any cache is dropped, or the rows would be rebuilt
        // differently and the anchors would name other ones.
        let positions = positions(&next);
        let anchors = self.anchors(&next, &positions);
        // Before the equality check: a guard can finish while its hook
        // session stays unchanged.
        let dropped = self.forget_changing_sets(&next);
        if next == self.sessions && !dropped {
            return;
        }
        self.remap_open_rows(&next, &positions);
        drop(positions);
        let old = std::mem::replace(&mut self.sessions, next);
        self.forget_insights(&old);
        self.forget_attention(&old);
        self.restore(anchors);
    }

    /// Another width wraps text into more or fewer rows.
    pub(super) fn resize(&mut self, columns: u16) {
        let anchors = self.anchors(&self.sessions, &positions(&self.sessions));
        self.width.set(super::draw::text_width(columns));
        self.restore(anchors);
    }

    fn anchors(&self, next: &[Session], positions: &Positions) -> Anchors {
        let rows = self.rows();
        let selected = rows.get(self.selected);
        let before = &rows[..self.selected.min(rows.len())];
        Anchors {
            change: selected.and_then(|r| self.change_anchor(r, before)),
            insight: selected.and_then(|r| self.insight_anchor(r, before)),
            attention: selected.and_then(|r| self.attention_anchor(r, before)),
            call: selected.and_then(|r| self.call_anchor(r, next, positions)),
            detail_offset: detail_offset(before),
        }
    }

    fn restore(&mut self, anchors: Anchors) {
        self.restore_call_selection(anchors.call, anchors.detail_offset);
        if let Some(anchor) = anchors.change {
            self.restore_change_selection(anchor);
        }
        if let Some(anchor) = anchors.insight {
            self.restore_insight_selection(anchor);
        }
        if let Some(anchor) = anchors.attention {
            self.restore_attention_selection(anchor);
        }
    }

    fn change_anchor(&self, selected: &Row, before: &[Row]) -> Option<ChangeAnchor> {
        is_change(selected).then(|| ChangeAnchor {
            kind: selected.kind,
            label: self.label(selected.session),
            set: selected.set,
            file: selected.file,
            patch_offset: patch_offset(selected, before),
        })
    }

    /// Where the old session `i` is in `next`.
    fn remap_session(&self, positions: &Positions, i: usize) -> Option<usize> {
        positions.get(&self.sessions[i].label).copied()
    }

    /// Where the old call `j` of the old session `i` is in `next`.
    fn remap_entry(
        &self,
        next: &[Session],
        positions: &Positions,
        i: usize,
        j: usize,
    ) -> Option<(usize, usize)> {
        let new_i = self.remap_session(positions, i)?;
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
    }

    /// Moves the opened sessions and calls to their new indices and opens
    /// sessions that are new.
    fn remap_open_rows(&mut self, next: &[Session], positions: &Positions) {
        self.open_sessions = self
            .open_sessions
            .iter()
            .filter_map(|&i| self.remap_session(positions, i))
            .collect();
        self.open_entries = self
            .open_entries
            .iter()
            .filter_map(|&(i, j)| self.remap_entry(next, positions, i, j))
            .collect();
        for (i, s) in next.iter().enumerate() {
            if !self.sessions.iter().any(|old| old.label == s.label) {
                self.open_sessions.insert(i);
            }
        }
    }

    /// Change and insight rows carry `entry: 0` even in sessions without
    /// calls; they are found again through their own anchors, with the
    /// session as fallback.
    fn call_anchor(
        &self,
        selected: &Row,
        next: &[Session],
        positions: &Positions,
    ) -> Option<CallAnchor> {
        if matches!(selected.kind, RowKind::Entry | RowKind::Detail)
            && let Some((i, j)) =
                self.remap_entry(next, positions, selected.session, selected.entry)
        {
            return Some((selected.kind, i, j));
        }
        let i = self.remap_session(positions, selected.session)?;
        Some((RowKind::Session, i, 0))
    }

    fn restore_call_selection(&mut self, anchor: Option<CallAnchor>, detail_offset: usize) {
        let Some((kind, i, j)) = anchor else {
            self.clamp();
            return;
        };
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
    }

    fn restore_change_selection(&mut self, anchor: ChangeAnchor) {
        let rows = self.rows();
        let same = |x: &Row| {
            x.kind == anchor.kind
                && self.sessions[x.session].label == anchor.label
                && x.set == anchor.set
                && (anchor.kind == RowKind::Changes || x.file == anchor.file)
        };
        if let Some(i) = rows.iter().position(same) {
            let target = i + anchor.patch_offset;
            self.selected = if rows.get(target).is_some_and(same) {
                target
            } else {
                i
            };
        }
    }

    /// Drops cached change sets that may still change: a guard or race that
    /// was unfinished or unknown, or a hook session that started a new
    /// guard. Returns whether any was dropped. Only sets already in the cache
    /// (the ones shown) are recomputed, so the cost per tick stays bounded.
    fn forget_changing_sets(&self, next: &[Session]) -> bool {
        let still_open = |c: &ChangeSet| c.note.as_deref() == Some(changes::STILL_RUNNING);
        // An unknown guard or race set can become known without its session
        // changing (guard finishing, snapshot written after the record).
        let may_resolve = |c: &ChangeSet| c.changes.is_none() && c.origin != "none";
        let mut dropped = false;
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
                dropped = true;
            }
            keep
        });
        *self.snapshots.borrow_mut() = None;
        dropped
    }
}

fn positions(sessions: &[Session]) -> Positions<'_> {
    let labels = sessions.iter().enumerate();
    labels.map(|(i, s)| (&s.label, i)).collect()
}

fn is_change(r: &Row) -> bool {
    matches!(r.kind, RowKind::Changes | RowKind::File | RowKind::Patch)
}

/// Detail lines directly above the selection.
fn detail_offset(before: &[Row]) -> usize {
    before
        .iter()
        .rev()
        .take_while(|r| r.kind == RowKind::Detail)
        .count()
}

/// Lines of the same patch above the selection; 0 outside a patch.
fn patch_offset(selected: &Row, before: &[Row]) -> usize {
    if selected.kind != RowKind::Patch {
        return 0;
    }
    before
        .iter()
        .rev()
        .take_while(|r| {
            r.kind == RowKind::Patch
                && r.session == selected.session
                && r.set == selected.set
                && r.file == selected.file
        })
        .count()
}
