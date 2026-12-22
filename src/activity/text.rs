//! Human-readable descriptions and the plain-text outline.

use std::collections::HashMap;

use super::model::{Entry, is_mcp};
use super::sessions::Session;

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
    let text = match e.tool.as_str() {
        "Bash" | "PowerShell" => pick(&["command"]),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            pick(&["file_path", "notebook_path"])
        }
        "Grep" | "Glob" => pick(&["pattern"]),
        "WebFetch" => pick(&["url"]),
        "WebSearch" => pick(&["query"]),
        "Agent" | "Task" => pick(&["description", "prompt"]),
        _ => None,
    }
    .unwrap_or_else(|| i.to_string());
    let one_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::error::sanitize_diagnostic(&one_line, 300)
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
    use crate::style::{self, paint};
    let mut out = String::new();
    for s in sessions {
        let failed = s.entries.iter().filter(|e| e.ok == Some(false)).count();
        let top: Vec<String> = summary(&s.entries)
            .into_iter()
            .take(5)
            .map(|(t, n)| format!("{}\u{d7}{n}", crate::error::sanitize_diagnostic(&t, 400)))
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
        let unreadable = if s.unreadable_lines > 0 {
            format!("  ({} unreadable line(s))", s.unreadable_lines)
        } else {
            String::new()
        };
        out.push_str(&format!(
            "{}  {}  {} call(s)  {}{}{}\n",
            paint(
                colour,
                style::BOLD,
                &crate::error::sanitize_diagnostic(&s.label, 400)
            ),
            when,
            s.entries.len(),
            top.join(" "),
            failed_note,
            unreadable,
        ));
        for e in &s.entries {
            let (mark, color) = match e.state.as_deref() {
                Some("running") => ("RUNNING", style::YELLOW),
                Some("interrupted") => ("INTERRUPTED", style::RED),
                Some("conflict") => ("CONFLICT", style::YELLOW),
                _ => match e.ok {
                    Some(true) => ("\u{2713}", style::GREEN),
                    Some(false) => ("\u{2717}", style::RED),
                    None => ("?", style::YELLOW),
                },
            };
            let time = crate::timefmt::utc(e.ts_ms / 1000);
            let time = time.get(11..19).unwrap_or("--:--:--");
            let shown_tool = crate::error::sanitize_diagnostic(&e.tool, 400);
            let tool = if is_mcp(&e.tool) {
                paint(colour, style::CYAN, &shown_tool)
            } else {
                shown_tool
            };
            let kind = e.agent_type.as_deref().map_or(String::new(), |k| {
                format!(" [{}]", crate::error::sanitize_diagnostic(k, 128))
            });
            let launched = e.launched_agent.as_deref().map_or(String::new(), |id| {
                // By chars: a byte slice could split a multi-byte character.
                let short: String = id.chars().take(8).collect();
                format!(
                    "  \u{2192} subagent {}{}",
                    crate::error::sanitize_diagnostic(&short, 64),
                    if e.launch.as_deref() == Some("async_launched") {
                        " (background)"
                    } else {
                        ""
                    }
                )
            });
            out.push_str(&format!(
                "  {} {} {}{}{}  {}{}{}\n",
                paint(colour, style::DIM, time),
                paint(colour, color, mark),
                if e.subagent { "\u{21b3} " } else { "" },
                tool,
                kind,
                describe(e),
                launched,
                e.duration_ms
                    .map_or(String::new(), |d| format!("  {}", format_duration(d))),
            ));
            if expand {
                if let Some(err) = &e.error {
                    out.push_str(&format!(
                        "      error: {}\n",
                        crate::error::sanitize_diagnostic(err, 2000)
                    ));
                }
                let pretty = serde_json::to_string_pretty(&e.input).unwrap_or_default();
                for line in pretty.lines() {
                    out.push_str(&format!(
                        "      {}\n",
                        crate::error::sanitize_diagnostic(line, 2000)
                    ));
                }
            }
        }
    }
    out
}
