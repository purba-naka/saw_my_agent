//! Human-readable descriptions and the plain-text outline.

use std::collections::HashMap;

use super::model::{Entry, IDENTIFYING_FIELDS};
use super::sessions::Session;
use super::tools::{batched, canonical, file_path, is_mcp};
use crate::error::sanitize_diagnostic;
use crate::style::{self, paint};

// Output limits passed to `sanitize_diagnostic`.
const MAX_DESCRIPTION_CHARS: usize = 300;
const MAX_NAME_CHARS: usize = 400;
const MAX_KIND_CHARS: usize = 128;
const MAX_DETAIL_CHARS: usize = 2000;
const MAX_SHORT_ID_OUTPUT: usize = 64;

/// Tools listed in a session's header.
const TOP_TOOLS: usize = 5;
/// Characters of a launched subagent's ID that are shown.
const SHORT_ID_CHARS: usize = 8;
/// Where `HH:MM:SS` sits in `timefmt::utc` output.
const TIME_OF_DAY: std::ops::Range<usize> = 11..19;

/// Tool names with counts, most used first (ties by name).
pub fn summary(entries: &[Entry]) -> Vec<(String, usize)> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for e in entries {
        *counts.entry(&e.tool).or_default() += 1;
    }
    let mut v: Vec<(String, usize)> = counts
        .into_iter()
        .map(|(k, n)| (k.to_string(), n))
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v
}

/// Short human description of a call: the file, command, pattern or URL it
/// targeted. Control characters are escaped; the result is one line.
pub fn describe(e: &Entry) -> String {
    let i = &e.input;
    if i.is_null() {
        return "—".into();
    }
    let pick = |keys: &[&str]| keys.iter().find_map(|k| i[*k].as_str()).map(str::to_owned);
    let text = match canonical(&e.tool) {
        "Bash" | "PowerShell" => pick(&["command"]),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            file_path(&e.tool, i).map(str::to_owned)
        }
        "Grep" | "Glob" => pick(&["pattern"]),
        "WebFetch" => pick(&["url"]),
        "WebSearch" => pick(&["query"]),
        "Agent" | "Task" => pick(&["description", "prompt"]),
        "batch" => batched(&e.tool, i).map(|calls| {
            let names: Vec<&str> = calls.iter().map(|(tool, _)| *tool).collect();
            format!("batch of {}", names.join(", "))
        }),
        _ => None,
    }
    // A truncated input is mostly preview text; any kept field says more.
    .or_else(|| {
        (i["_truncated"] == true)
            .then(|| pick(&IDENTIFYING_FIELDS))
            .flatten()
    })
    .unwrap_or_else(|| i.to_string());
    let one_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    sanitize_diagnostic(&one_line, MAX_DESCRIPTION_CHARS)
}

/// `850ms`, `3.5s`, `2m12s`: one format for the browser and the text outline.
pub fn format_duration(ms: u64) -> String {
    match ms {
        0..1000 => format!("{ms}ms"),
        1000..60_000 => format!("{:.1}s", ms as f64 / 1000.0),
        _ => format!("{}m{:02}s", ms / 60_000, ms % 60_000 / 1000),
    }
}

/// Plain or coloured outline of the sessions for non-interactive use.
/// `expand` adds the full input of every call.
pub fn render_text(sessions: &[Session], expand: bool, colour: bool) -> String {
    let mut out = String::new();
    for s in sessions {
        out.push_str(&session_header(s, colour));
        for e in &s.entries {
            out.push_str(&call_line(e, colour));
            if expand {
                push_details(&mut out, e);
            }
        }
    }
    out
}

fn session_header(s: &Session, colour: bool) -> String {
    let failed = s.entries.iter().filter(|e| e.ok == Some(false)).count();
    let top: Vec<String> = summary(&s.entries)
        .into_iter()
        .take(TOP_TOOLS)
        .map(|(t, n)| format!("{}\u{d7}{n}", sanitize_diagnostic(&t, MAX_NAME_CHARS)))
        .collect();
    let when = if s.started_ms == 0 {
        "unknown time".to_string()
    } else {
        crate::timefmt::utc(s.started_ms / 1000)
    };
    let failed_note = if failed > 0 {
        paint(colour, style::RED, &format!("  {failed} failed"))
    } else {
        String::new()
    };
    let calls = if s.not_loaded {
        "calls not loaded (log over read limit)".to_owned()
    } else {
        format!("{} call(s)", s.entries.len())
    };
    let unreadable = if s.unreadable_lines > 0 && !s.not_loaded {
        format!("  ({} unreadable line(s))", s.unreadable_lines)
    } else {
        String::new()
    };
    format!(
        "{}  {}  {calls}  {}{}{}\n",
        paint(
            colour,
            style::BOLD,
            &sanitize_diagnostic(&s.label, MAX_NAME_CHARS)
        ),
        when,
        top.join(" "),
        failed_note,
        unreadable,
    )
}

/// The outcome mark and its colour.
fn outcome_mark(e: &Entry) -> (&'static str, &'static str) {
    match e.state.as_deref() {
        Some("running") => ("RUNNING", style::YELLOW),
        Some("interrupted") => ("INTERRUPTED", style::RED),
        Some("conflict") => ("CONFLICT", style::YELLOW),
        _ => match e.ok {
            Some(true) => ("\u{2713}", style::GREEN),
            Some(false) => ("\u{2717}", style::RED),
            None => ("?", style::YELLOW),
        },
    }
}

/// Names the subagent an Agent call launched; empty for other calls.
fn launched_note(e: &Entry) -> String {
    e.launched_agent.as_deref().map_or(String::new(), |id| {
        // By chars: a byte slice could split a multi-byte character.
        let short: String = id.chars().take(SHORT_ID_CHARS).collect();
        format!(
            "  \u{2192} subagent {}{}",
            sanitize_diagnostic(&short, MAX_SHORT_ID_OUTPUT),
            if e.launch.as_deref() == Some("async_launched") {
                " (background)"
            } else {
                ""
            }
        )
    })
}

fn call_line(e: &Entry, colour: bool) -> String {
    let (mark, color) = outcome_mark(e);
    let time = crate::timefmt::utc(e.ts_ms / 1000);
    let time = time.get(TIME_OF_DAY).unwrap_or("--:--:--");
    let shown_tool = sanitize_diagnostic(&e.tool, MAX_NAME_CHARS);
    let tool = if is_mcp(&e.tool) {
        paint(colour, style::CYAN, &shown_tool)
    } else {
        shown_tool
    };
    let kind = e.agent_type.as_deref().map_or(String::new(), |k| {
        format!(" [{}]", sanitize_diagnostic(k, MAX_KIND_CHARS))
    });
    format!(
        "  {} {} {}{}{}  {}{}{}\n",
        paint(colour, style::DIM, time),
        paint(colour, color, mark),
        if e.subagent { "\u{21b3} " } else { "" },
        tool,
        kind,
        describe(e),
        launched_note(e),
        e.duration_ms
            .map_or(String::new(), |d| format!("  {}", format_duration(d))),
    )
}

/// The lines `expand` adds under a call: its error and full input.
fn push_details(out: &mut String, e: &Entry) {
    if let Some(err) = &e.error {
        out.push_str(&format!(
            "      error: {}\n",
            sanitize_diagnostic(err, MAX_DETAIL_CHARS)
        ));
    }
    let pretty = serde_json::to_string_pretty(&e.input).unwrap_or_default();
    for line in pretty.lines() {
        out.push_str(&format!(
            "      {}\n",
            sanitize_diagnostic(line, MAX_DETAIL_CHARS)
        ));
    }
}
