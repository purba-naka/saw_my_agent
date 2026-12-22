//! The indented outline printed by `activity --insights`.

use super::{Insights, Observation, ObservationKind, ToolStat, one_line};
use crate::activity::{Entry, Session, describe, format_duration};
use crate::style::{self, Cell, paint};

const TOP_TOOLS: usize = 10;
const TOP_FILES: usize = 15;
/// Evidence lines shown under one observation; `Insights` has all of them.
const EVIDENCE: usize = 5;
/// Where `HH:MM:SS` sits in `timefmt::utc` output.
const TIME_OF_DAY: std::ops::Range<usize> = 11..19;

/// `session` must be the one `insights` was computed from.
pub fn render_text(insights: &Insights, session: &Session, colour: bool) -> String {
    let counts = match (insights.calls, insights.with_input) {
        (Some(calls), Some(input)) => format!("{calls} call(s), {input} with recorded input"),
        _ => "calls not loaded".into(),
    };
    let mut out = format!("  {}: {counts}\n", paint(colour, style::BOLD, "Insights"));
    push_observations(&mut out, &insights.observations, session, colour);
    push_tools(&mut out, "Tools", &insights.tools, colour);
    push_tools(&mut out, "MCP servers", &insights.servers, colour);
    push_files(&mut out, insights, colour);
    if !insights.notes.is_empty() {
        push_heading(&mut out, "Notes", colour);
        for note in &insights.notes {
            out.push_str(&format!("      {}\n", paint(colour, style::DIM, note)));
        }
    }
    out
}

fn push_heading(out: &mut String, title: &str, colour: bool) {
    out.push_str(&format!("    {}\n", paint(colour, style::BOLD, title)));
}

fn push_more(out: &mut String, indent: &str, hidden: usize) {
    if hidden > 0 {
        out.push_str(&format!("{indent}… and {hidden} more\n"));
    }
}

fn push_observations(out: &mut String, found: &[Observation], session: &Session, colour: bool) {
    if found.is_empty() {
        return;
    }
    push_heading(out, "Observations to review", colour);
    for o in found {
        out.push_str(&format!(
            "      {} {}\n",
            paint(colour, style::YELLOW, "•"),
            one_line(&o.text)
        ));
        let calls = o.calls.iter().take(EVIDENCE);
        for e in calls.filter_map(|&i| session.entries.get(i)) {
            out.push_str(&evidence_line(e, colour));
        }
        push_more(out, "          ", o.calls.len().saturating_sub(EVIDENCE));
        // Other kinds already name their one file in the text.
        if o.kind == ObservationKind::ChangedWithoutEdit {
            for path in o.paths.iter().take(TOP_FILES) {
                out.push_str(&format!("          {}\n", one_line(path)));
            }
            push_more(out, "          ", o.paths.len().saturating_sub(TOP_FILES));
        }
    }
}

/// `clock tool target`.
pub(crate) fn evidence_line(e: &Entry, colour: bool) -> String {
    let time = crate::timefmt::utc(e.ts_ms / 1000);
    let time = time.get(TIME_OF_DAY).unwrap_or("--:--:--");
    format!(
        "          {} {} {}\n",
        paint(colour, style::DIM, time),
        one_line(&e.tool),
        one_line(&describe(e))
    )
}

fn push_tools(out: &mut String, title: &str, stats: &[ToolStat], colour: bool) {
    if stats.is_empty() {
        return;
    }
    push_heading(out, title, colour);
    // An unknown duration is a dash, never zero.
    let time = |ms: Option<u64>| Cell::plain(ms.map_or("—".to_owned(), format_duration));
    let rows: Vec<Vec<Cell>> = stats
        .iter()
        .take(TOP_TOOLS)
        .map(|s| {
            vec![
                Cell::plain(one_line(&s.name)),
                Cell::plain(s.calls.to_string()),
                Cell::plain(s.failed.to_string()),
                Cell::plain(s.unknown.to_string()),
                time(s.total_ms),
                time(s.median_ms),
            ]
        })
        .collect();
    let headers = ["Name", "Calls", "Failed", "Unknown", "Total", "Median"];
    push_table(out, &style::table(colour, &headers, &rows));
    push_more(out, "      ", stats.len().saturating_sub(TOP_TOOLS));
}

fn push_files(out: &mut String, insights: &Insights, colour: bool) {
    if insights.files.is_empty() {
        return;
    }
    push_heading(out, "Files", colour);
    let rows: Vec<Vec<Cell>> = insights
        .files
        .iter()
        .take(TOP_FILES)
        .map(|f| {
            let changed = match f.changed {
                Some(letter) => Cell::colored(letter.to_string(), style::change_color(letter)),
                None => Cell::plain("—"),
            };
            vec![
                Cell::plain(f.reads.to_string()),
                Cell::plain(f.edits.to_string()),
                changed,
                Cell::plain(one_line(&f.path)),
            ]
        })
        .collect();
    let headers = ["Reads", "Edits", "Changed", "Path"];
    push_table(out, &style::table(colour, &headers, &rows));
    push_more(
        out,
        "      ",
        insights.files.len().saturating_sub(TOP_FILES),
    );
}

fn push_table(out: &mut String, table: &str) {
    for line in table.lines() {
        out.push_str(&format!("      {line}\n"));
    }
}
