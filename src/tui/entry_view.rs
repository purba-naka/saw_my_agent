//! How one recorded call looks: its state, table columns and detail lines.

use std::collections::HashMap;

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::activity::{Entry, IDENTIFYING_FIELDS, describe, is_mcp, mcp_server};
use crate::error::sanitize_diagnostic;
use crate::timefmt::utc;

use super::text::{clean, clock, dim, display_tool, fit, fmt_duration, wrap};

pub(super) fn state(e: &Entry) -> &str {
    match e.state.as_deref() {
        Some(s @ ("running" | "success" | "failed" | "interrupted" | "conflict")) => s,
        None if e.ok == Some(true) => "success",
        None if e.ok == Some(false) => "failed",
        _ => "unknown",
    }
}

pub(super) fn duration(e: &Entry) -> Option<u64> {
    if state(e) != "running" {
        return e.duration_ms;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    (now.as_millis() as u64).checked_sub(e.ts_ms)
}

/// Parent of each child, and children of each parent in `vis` order.
type Links = (HashMap<usize, usize>, HashMap<usize, Vec<usize>>);

/// Which visible call launched each visible subagent call: hook records link
/// through the Agent call's `launched_agent`, race streams through
/// `parent_call`. Unlinked calls are absent and stay flat. Built in one pass
/// so drawing the tree is linear in the number of calls.
pub(super) fn link_children(entries: &[Entry], vis: &[usize]) -> Links {
    let mut by_agent = HashMap::new();
    let mut by_call = HashMap::new();
    for &i in vis {
        let e = &entries[i];
        if matches!(e.tool.as_str(), "Agent" | "Task") {
            if let Some(agent) = &e.launched_agent {
                by_agent.insert(agent.as_str(), i);
            }
            if let Some(call) = &e.call_id {
                by_call.insert(call.as_str(), i);
            }
        }
    }
    let mut parents = HashMap::new();
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    for &i in vis {
        let e = &entries[i];
        let parent = e
            .agent_id
            .as_deref()
            .and_then(|a| by_agent.get(a))
            .or_else(|| e.parent_call.as_deref().and_then(|c| by_call.get(c)));
        if let Some(&p) = parent.filter(|&&p| p != i) {
            parents.insert(i, p);
            children.entry(p).or_default().push(i);
        }
    }
    (parents, children)
}

pub(super) fn columns(
    width: usize,
    row: Option<(&Entry, bool)>,
    root: &std::path::Path,
    prefix: &str,
) -> Line<'static> {
    let mut cells = Vec::new();
    let wide = width >= 72;
    let tool_width = if width >= 110 {
        20
    } else if wide {
        16
    } else {
        (width / 4).min(12)
    };
    let show_duration = width >= 48;
    let mut fields = vec![
        (2, ""),
        (if wide { 8 } else { 0 }, "TIME UTC"),
        (if wide { 11 } else { 1 }, if wide { "STATUS" } else { "S" }),
        (tool_width, "TOOL"),
        (0, "TARGET / ACTION"),
        (if show_duration { 9 } else { 0 }, "DURATION"),
    ];
    let used: usize = fields.iter().filter(|f| f.0 > 0).map(|f| f.0 + 3).sum();
    fields[4].0 = width.saturating_sub(used);
    let mut values: Vec<_> = fields
        .iter()
        .map(|(_, label)| (label.to_string(), Color::LightCyan))
        .collect();
    if let Some((e, open)) = row {
        let (status, color) = match state(e) {
            "running" => (if wide { "▶ RUNNING" } else { "▶" }, Color::Cyan),
            "interrupted" => (if wide { "INTERRUPTED" } else { "!" }, Color::Yellow),
            "conflict" => (if wide { "CONFLICT" } else { "≠" }, Color::LightRed),
            "success" => (if wide { "✓ SUCCESS" } else { "✓" }, Color::Green),
            "failed" => (if wide { "✗ FAILED" } else { "✗" }, Color::LightRed),
            _ => (if wide { "? UNKNOWN" } else { "?" }, Color::Yellow),
        };
        let tool_color = match e.tool.as_str() {
            _ if is_mcp(&e.tool) => Color::Cyan,
            "Bash" | "PowerShell" => Color::LightMagenta,
            "Read" => Color::LightBlue,
            "Edit" => Color::Yellow,
            "Write" => Color::Green,
            _ => Color::White,
        };
        let tool = mcp_server(&e.tool).unwrap_or(&e.tool);
        let target = if let Some((_, method)) = e
            .tool
            .strip_prefix("mcp__")
            .and_then(|s| s.split_once("__"))
        {
            method.to_string()
        } else if e.input["_truncated"] == true
            && !IDENTIFYING_FIELDS.iter().any(|k| e.input[*k].is_string())
        {
            format!("Input truncated · {} bytes", e.input["_bytes"])
        } else if let Some(path) = e.input["file_path"].as_str() {
            let path = std::path::Path::new(path);
            path.strip_prefix(root)
                .unwrap_or(path)
                .display()
                .to_string()
        } else if let Some(query) = e.input["query"].as_str() {
            query.to_owned()
        } else {
            let desc = describe(e);
            if desc.starts_with(['{', '[']) {
                "View input".into()
            } else {
                desc
            }
        };
        let target = if e.launch.as_deref() == Some("async_launched") {
            format!("background · {target}")
        } else {
            target
        };
        values = vec![
            (if open { " ▾" } else { " ▸" }.into(), Color::LightCyan),
            (clock(e.ts_ms), Color::Gray),
            (status.into(), color),
            (format!("{prefix}{}", clean(tool)), tool_color),
            (clean(&target).replace('\n', " "), Color::White),
            (duration(e).map_or("—".into(), fmt_duration), Color::Gray),
        ];
    }
    for ((n, _), (value, color)) in fields.into_iter().zip(values) {
        if n == 0 {
            continue;
        }
        if !cells.is_empty() {
            cells.push(Span::styled(" │ ", dim()));
        }
        cells.push(Span::styled(fit(&value, n), Style::default().fg(color)));
    }
    Line::from(cells)
}

fn subagent_label(e: &Entry) -> String {
    if !e.subagent {
        return "no".into();
    }
    let mut label = String::from("yes");
    if let Some(kind) = &e.agent_type {
        label.push_str(&format!(" · {}", clean(kind)));
    }
    if let Some(id) = &e.agent_id {
        label.push_str(&format!(" · id {}", id.chars().take(8).collect::<String>()));
    }
    label
}

pub(super) fn detail_lines(e: &Entry, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let status = state(e);
    let mut head = vec![
        format!("tool: {}", display_tool(&e.tool)),
        format!("full name: {}", clean(&e.tool)),
        format!("status: {status}"),
        format!(
            "duration: {}",
            duration(e).map_or("unknown".to_string(), fmt_duration)
        ),
        format!("time: {}", utc(e.ts_ms / 1000)),
        format!("subagent: {}", subagent_label(e)),
        e.launched_agent.as_ref().map_or_else(String::new, |id| {
            format!(
                "launched: subagent {}{}",
                id.chars().take(8).collect::<String>(),
                if e.launch.as_deref() == Some("async_launched") {
                    " (background)"
                } else {
                    ""
                }
            )
        }),
    ];
    if let Some(err) = &e.error {
        head.push(format!("error: {}", clean(err)));
    }
    for l in head.into_iter().filter(|l| !l.is_empty()) {
        wrap(&l, width, &mut out);
    }
    if e.input.get("_truncated").is_some() {
        wrap(
            "input was truncated when recorded; showing the preview:",
            width,
            &mut out,
        );
    }
    out.push("input:".to_string());
    if let Some(map) = e.input.as_object() {
        for (key, value) in map {
            let text = value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| serde_json::to_string_pretty(value).unwrap_or_default());
            wrap(
                &format!(
                    "  {}: {}",
                    clean(key),
                    sanitize_diagnostic(&text, 65536).replace('\t', "    ")
                ),
                width,
                &mut out,
            );
        }
    } else {
        wrap(&clean(&e.input.to_string()), width, &mut out);
    }
    out
}
