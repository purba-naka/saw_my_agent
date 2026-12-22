//! Draws the frame: header, filter bar, column labels, list and footer.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarState};

use crate::activity::is_mcp;

use super::entry_view::{columns, state};
use super::text::clean;
use super::{App, RowKind};

const HELP: &str = " ↑↓ Move   Enter/Click Details   Tab Filter   / Search   q quit   e/c Expand/Collapse   m MCP   f Failed";

/// The last column is for the scroll bar.
pub(super) fn text_width(columns: u16) -> usize {
    columns.saturating_sub(1) as usize
}

impl App {
    pub(super) fn header(&self) -> Line<'static> {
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
        self.width.set(text_width(body.width));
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
