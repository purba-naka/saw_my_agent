//! Reading an agent's `stream-json` output into `Metrics` and an event log.
//! Only event kinds are written to the log, never their payloads.

use super::Metrics;
use crate::activity::{Recorder, launches};
use crate::{Error, Result};
use serde_json::{Value, json};
use std::io::{BufRead, Write};

/// Longer event lines are dropped (and counted) instead of being buffered.
const MAX_LINE: usize = 1024 * 1024;
const MAX_EVENTS: usize = 100_000;
const MAX_SESSION_ID_LEN: usize = 128;

pub(super) fn parse(reader: impl BufRead, log: impl Write) -> Result<Metrics> {
    parse_with(reader, log, None)
}

pub(super) fn parse_with(
    mut reader: impl BufRead,
    log: impl Write,
    mut activity: Option<&mut Recorder>,
) -> Result<Metrics> {
    let mut m = Metrics::default();
    let mut line = Vec::new();
    let mut log = EventLog {
        out: log,
        stored: 0,
    };
    let mut subagents = 0u64;
    loop {
        match read_line(&mut reader, &mut line)? {
            Line::Complete => {}
            Line::Oversized => {
                m.dropped_events += 1;
                continue;
            }
            Line::End => break,
        }
        let Ok(v) = serde_json::from_slice::<Value>(&line) else {
            m.dropped_events += 1;
            continue;
        };
        match v["type"].as_str() {
            Some("result") => {
                apply_result(&v, subagents, &mut m);
                log.record("result", &mut m)?;
            }
            Some("system") if v["subtype"] == "init" => log.record("session_started", &mut m)?,
            Some("assistant" | "user") => {
                let activity = activity.as_deref_mut();
                record_blocks(&v, &mut subagents, activity, &mut log, &mut m)?;
            }
            _ => {}
        }
    }
    Ok(m)
}

enum Line {
    Complete,
    Oversized,
    End,
}

/// Reads one line into `line`. An oversized line is still consumed to its end,
/// so the next call starts at the following event.
fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> Result<Line> {
    line.clear();
    let mut oversized = false;
    loop {
        let chunk = reader
            .fill_buf()
            .map_err(|e| Error::io("reading event", e))?;
        if chunk.is_empty() {
            break;
        }
        let newline = chunk.iter().position(|&b| b == b'\n');
        let take = newline.map_or(chunk.len(), |n| n + 1);
        if !oversized && line.len() + take <= MAX_LINE {
            line.extend_from_slice(&chunk[..take]);
        } else {
            oversized = true;
        }
        reader.consume(take);
        if newline.is_some() {
            break;
        }
    }
    Ok(if oversized {
        Line::Oversized
    } else if line.is_empty() {
        Line::End
    } else {
        Line::Complete
    })
}

/// Numbered event-kind log, capped at `MAX_EVENTS` records.
struct EventLog<W: Write> {
    out: W,
    stored: usize,
}

impl<W: Write> EventLog<W> {
    fn record(&mut self, kind: &str, metrics: &mut Metrics) -> Result<()> {
        if self.stored >= MAX_EVENTS {
            metrics.dropped_events += 1;
            return Ok(());
        }
        self.stored += 1;
        writeln!(self.out, "{}", json!({"v":1,"seq":self.stored,"kind":kind}))
            .map_err(|e| Error::io("recording event", e))
    }
}

/// Copies the final `result` event's totals into `m`.
fn apply_result(v: &Value, subagents: u64, m: &mut Metrics) {
    m.completed = v["is_error"] == false && v["subtype"] == "success";
    m.session_id = v["session_id"]
        .as_str()
        .filter(|s| valid_session_id(s))
        .map(str::to_owned);
    // `usage` covers only the main conversation; `modelUsage` covers
    // the whole session including subagents and matches
    // `total_cost_usd` (observed with Claude Code 2.1.350), so prefer it.
    let usage = &v["usage"];
    m.input_tokens = model_usage_sum(v, "inputTokens").or(usage["input_tokens"].as_u64());
    m.output_tokens = model_usage_sum(v, "outputTokens").or(usage["output_tokens"].as_u64());
    m.cache_read_tokens =
        model_usage_sum(v, "cacheReadInputTokens").or(usage["cache_read_input_tokens"].as_u64());
    m.cache_creation_tokens = model_usage_sum(v, "cacheCreationInputTokens")
        .or(usage["cache_creation_input_tokens"].as_u64());
    m.subagents = Some(subagents);
    m.permission_denials = v["permission_denials"].as_array().map(|a| a.len() as u64);
    m.cost_usd = v["total_cost_usd"].as_f64().filter(|x| *x > 0.0);
}

/// Handles the content blocks of one `assistant` or `user` message.
fn record_blocks(
    v: &Value,
    subagents: &mut u64,
    mut activity: Option<&mut Recorder>,
    log: &mut EventLog<impl Write>,
    m: &mut Metrics,
) -> Result<()> {
    let top_level = v["parent_tool_use_id"].is_null();
    let Some(blocks) = v["message"]["content"].as_array() else {
        return Ok(());
    };
    for block in blocks {
        if top_level && block["type"] == "tool_use" {
            let tool = block["name"].as_str().unwrap_or_default();
            *subagents += launches(tool, &block["input"]) as u64;
        }
        if let Some(rec) = activity.as_mut() {
            record_activity(rec, v, block);
        }
        let kind = match block["type"].as_str() {
            Some("tool_use") => "tool_call",
            Some("tool_result") => "tool_result",
            Some("text") => "text",
            _ => continue,
        };
        log.record(kind, m)?;
    }
    Ok(())
}

/// Forwards a tool call or its outcome to the activity log.
fn record_activity(rec: &mut Recorder, message: &Value, block: &Value) {
    match block["type"].as_str() {
        Some("tool_use") => rec.tool_use(
            block["id"].as_str().unwrap_or(""),
            block["name"].as_str().unwrap_or("unknown"),
            &block["input"],
            !message["parent_tool_use_id"].is_null(),
            message["parent_tool_use_id"].as_str(),
        ),
        Some("tool_result") => rec.tool_result(
            block["tool_use_id"].as_str().unwrap_or(""),
            block["is_error"] == true,
        ),
        _ => {}
    }
}

/// Sum of one counter across every model in `modelUsage`. Unknown (None)
/// if the map is absent or empty, or any model lacks the counter: a partial
/// sum would look exact while undercounting.
fn model_usage_sum(result: &Value, key: &str) -> Option<u64> {
    let models = result["modelUsage"].as_object().filter(|m| !m.is_empty())?;
    models.values().map(|m| m[key].as_u64()).sum()
}

/// `all` is vacuously true for "", so emptiness must be rejected explicitly.
pub(super) fn valid_session_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_SESSION_ID_LEN
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
