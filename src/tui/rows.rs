//! Flattens sessions and calls into the visible rows, applying filters.

use std::collections::{HashMap, HashSet};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::activity::{Entry, describe, is_mcp};
use crate::timefmt::utc;

use super::entry_view::{columns, detail_lines, link_children, state};
use super::text::{clean, dim, fmt_duration};
use super::{App, Row, RowKind};

impl App {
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

    pub(super) fn visible_entries(&self, si: usize) -> Vec<usize> {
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
                Span::raw(if s.not_loaded {
                    "  calls not loaded (log over read limit)".to_owned()
                } else {
                    format!("  {} calls", vis.len())
                }),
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
            if s.unreadable_lines > 0 && !s.not_loaded {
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
                self.push_attention(si, width, &mut rows);
                self.push_insights(si, width, &mut rows);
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
}
