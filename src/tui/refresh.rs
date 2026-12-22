//! Live reload: swaps in new sessions while keeping selection and open rows.

use crate::activity::{Session, Source};
use crate::changes::{self, ChangeSet};
use crate::error::Result;

use super::{App, Row, RowKind};

impl App {
    pub(super) fn refresh(&mut self, next: Result<Vec<Session>>) {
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
}
