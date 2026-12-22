//! The aligned tool, server and file tables of an open `Insights` block. The
//! heading of each table carries its column names.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::insights::{FileStat, ToolStat};

use super::text::{clean, dim, display_tool, fit, fit_end, fmt_duration};

/// Where a heading and its rows start.
const HEADING_INDENT: &str = "    ";
const ROW_INDENT: &str = "      ";
/// The shortest useful name column.
const MIN_NAME: usize = 8;
const GAP: usize = 2;
/// Longer paths are cut, so their numbers stay close enough to follow.
const MAX_PATH: usize = 56;

struct Cell {
    text: String,
    style: Style,
}

/// A name column, then right-aligned columns under their titles.
struct Table {
    title: &'static str,
    name_width: usize,
    columns: Vec<(&'static str, usize)>,
    rows: Vec<(String, Vec<Cell>)>,
}

impl Table {
    /// Names are cut at the front: of a path or an MCP tool, the end tells it
    /// apart.
    fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let numbers: usize = self.columns.iter().map(|(_, w)| w + GAP).sum();
        let room = width.saturating_sub(ROW_INDENT.len() + numbers);
        let name_width = self.name_width.max(MIN_NAME).min(room.max(MIN_NAME));

        let title = Style::default()
            .fg(Color::LightCyan)
            .add_modifier(Modifier::BOLD);
        let mut heading = vec![
            Span::raw(HEADING_INDENT),
            Span::styled(fit(self.title, name_width + GAP), title),
        ];
        for (name, w) in &self.columns {
            heading.push(Span::styled(format!("{:GAP$}{name:>w$}", ""), dim()));
        }
        let mut out = vec![clip(heading, width)];
        for (name, cells) in &self.rows {
            let mut spans = vec![Span::raw(ROW_INDENT), Span::raw(fit_end(name, name_width))];
            for (cell, (_, w)) in cells.iter().zip(&self.columns) {
                let text = format!("{:GAP$}{:>w$}", "", cell.text);
                spans.push(Span::styled(text, cell.style));
            }
            out.push(clip(spans, width));
        }
        out
    }
}

/// Marks a cut with `…`, so a narrow screen never shows a shortened number as
/// if it were whole.
fn clip(spans: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let line = Line::from(spans);
    if line.width() <= width {
        return line;
    }
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    Line::from(Span::styled(
        fit(&text, width),
        Style::default().fg(Color::Gray),
    ))
}

/// Zero is dimmed so that the other numbers stand out.
fn count(n: usize, colour: Color) -> Cell {
    Cell {
        text: n.to_string(),
        style: if n == 0 {
            dim()
        } else {
            Style::default().fg(colour)
        },
    }
}

/// An unknown duration is a dash, never zero.
fn duration(ms: Option<u64>) -> Cell {
    Cell {
        text: ms.map_or_else(|| "—".to_owned(), fmt_duration),
        style: ms.map_or_else(dim, |_| Style::default().fg(Color::Gray)),
    }
}

fn longest<'a>(names: impl Iterator<Item = &'a str>) -> usize {
    names.map(|n| Line::raw(n).width()).max().unwrap_or(0)
}

/// The name column shared by the tool and server tables, so that their numbers
/// line up.
pub(super) fn tool_name_width(stats: &[ToolStat]) -> usize {
    let names: Vec<String> = stats.iter().map(|s| display_tool(&s.name)).collect();
    // A heading may run two columns past the names, into the gap.
    longest(names.iter().map(String::as_str)).max("MCP servers".len())
}

pub(super) fn tool_table(
    title: &'static str,
    stats: &[ToolStat],
    name_width: usize,
    top: usize,
    width: usize,
) -> Vec<Line<'static>> {
    if stats.is_empty() {
        return Vec::new();
    }
    let shown = &stats[..stats.len().min(top)];
    // Outcomes are usually all known; the column only appears when not.
    let any_unknown = shown.iter().any(|s| s.unknown > 0);
    let mut columns = vec![("Calls", 5), ("Failed", 6)];
    if any_unknown {
        columns.push(("Unknown", 7));
    }
    columns.extend([("Total", 7), ("Median", 7)]);
    let rows = shown.iter().map(|s| {
        let mut cells = vec![count(s.calls, Color::White), count(s.failed, Color::Red)];
        if any_unknown {
            cells.push(count(s.unknown, Color::Yellow));
        }
        cells.extend([duration(s.total_ms), duration(s.median_ms)]);
        (display_tool(&s.name), cells)
    });
    let table = Table {
        title,
        name_width,
        columns,
        rows: rows.collect(),
    };
    table.lines(width)
}

pub(super) fn file_table(files: &[FileStat], top: usize, width: usize) -> Vec<Line<'static>> {
    if files.is_empty() {
        return Vec::new();
    }
    let shown = &files[..files.len().min(top)];
    let any_changed = shown.iter().any(|f| f.changed.is_some());
    let mut columns = vec![("Reads", 5), ("Edits", 5)];
    if any_changed {
        columns.push(("Changed", 7));
    }
    let paths: Vec<String> = shown
        .iter()
        .map(|f| clean(&f.path).replace('\n', " "))
        .collect();
    let name_width = longest(paths.iter().map(String::as_str)).min(MAX_PATH);
    let rows = shown.iter().zip(paths).map(|(f, path)| {
        let mut cells = vec![count(f.reads, Color::White), count(f.edits, Color::White)];
        if any_changed {
            cells.push(Cell {
                text: f.changed.map_or_else(|| "—".to_owned(), String::from),
                style: f
                    .changed
                    .map_or_else(dim, |_| Style::default().fg(Color::Yellow)),
            });
        }
        (path, cells)
    });
    let table = Table {
        title: "Files",
        name_width,
        columns,
        rows: rows.collect(),
    };
    table.lines(width)
}
