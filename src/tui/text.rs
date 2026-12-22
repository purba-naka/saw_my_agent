//! Small text helpers: styling, sanitizing, fitting and wrapping.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::activity::{is_mcp, mcp_server};
use crate::error::sanitize_diagnostic;
use crate::timefmt::utc;

pub(super) fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

pub(super) fn clean(s: &str) -> String {
    sanitize_diagnostic(s, 2000).replace('\t', "    ")
}

pub(super) fn fmt_duration(ms: u64) -> String {
    crate::activity::format_duration(ms)
}

pub(super) fn clock(ts_ms: u64) -> String {
    utc(ts_ms / 1000)
        .get(11..19)
        .unwrap_or("??:??:??")
        .to_string()
}

/// `mcp__github__create_issue` -> `github›create_issue`.
pub(super) fn display_tool(tool: &str) -> String {
    match mcp_server(tool) {
        Some(server) if is_mcp(tool) => {
            let name = tool
                .strip_prefix("mcp__")
                .and_then(|r| r.split_once("__"))
                .map_or("", |(_, n)| n);
            format!("{}›{}", clean(server), clean(name))
        }
        _ => clean(tool),
    }
}

pub(super) fn fit(text: &str, width: usize) -> String {
    let line = Line::raw(text);
    let mut used = 0;
    let mut out = String::new();
    let clipped = line.width() > width;
    for g in line.styled_graphemes(Style::default()) {
        let n = Span::raw(g.symbol).width();
        if used + n + usize::from(clipped) > width {
            break;
        }
        used += n;
        out.push_str(g.symbol);
    }
    if clipped && width > 0 {
        out.push('…');
        used += 1;
    }
    out.push_str(&" ".repeat(width - used));
    out
}

/// Like `fit`, but keeps the end of `text`: what tells paths and tool names
/// apart.
pub(super) fn fit_end(text: &str, width: usize) -> String {
    let line = Line::raw(text);
    if line.width() <= width {
        return fit(text, width);
    }
    let graphemes: Vec<&str> = line
        .styled_graphemes(Style::default())
        .map(|g| g.symbol)
        .collect();
    // One column is taken by the `…`.
    let mut used = 1;
    let mut start = graphemes.len();
    while start > 0 {
        let n = Span::raw(graphemes[start - 1]).width();
        if used + n > width {
            break;
        }
        used += n;
        start -= 1;
    }
    fit(&format!("…{}", graphemes[start..].concat()), width)
}

/// Wraps at spaces where possible; continuation lines are indented two
/// columns past the original line so `key: value` blocks stay readable.
pub(super) fn wrap(text: &str, width: usize, out: &mut Vec<String>) {
    let width = width.max(8);
    for raw in text.split('\n') {
        let indent = raw.len() - raw.trim_start_matches(' ').len();
        let pad = " ".repeat((indent + 2).min(width / 2));
        let mut line = String::new();
        let mut used = 0;
        for word in raw.split_inclusive(' ') {
            let visible = Line::raw(word.trim_end_matches(' ')).width();
            if used + visible > width && !line.trim().is_empty() {
                out.push(line.trim_end().to_string());
                line = pad.clone();
                used = pad.len();
            }
            for g in Line::raw(word).styled_graphemes(Style::default()) {
                let n = Span::raw(g.symbol).width();
                if used + n > width {
                    if g.symbol == " " {
                        continue;
                    }
                    out.push(std::mem::take(&mut line));
                    line = pad.clone();
                    used = pad.len();
                }
                used += n;
                line.push_str(g.symbol);
            }
        }
        out.push(line.trim_end().to_string());
    }
}
