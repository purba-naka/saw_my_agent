//! Ingesting Claude Code hook payloads.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::model::{Entry, RecordingMode, clean_tool, now_ms, truncate_utf8};
use super::reader::check_path;
use super::sessions::activity_dir;
use super::settings::{HOOK_COMMAND, scan, settings_bytes};
use super::tools::file_calls;
use super::writer::{Writer, open_options};
use super::{EVENTS, agent_name, identifier, valid_session};
use crate::error::{Error, Result};
use crate::lock::Lock;
use crate::store::Repo;

/// A failed call's error message is kept up to this size.
const MAX_ERROR_BYTES: usize = 2000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Lifecycle {
    v: u32,
    pub event: String,
    session_id: String,
    pub ts_ms: u64,
    pub agent_id: Option<String>,
    pub agent_type: Option<String>,
    pub guard_id: Option<String>,
    /// SubagentStop only: the payload's own `agent_type` was missing or
    /// empty. Stored because `agent_type` above keeps only valid names, so
    /// `None` there cannot tell "no type" from "rejected type". Absent in
    /// logs written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) untyped: Option<bool>,
}

/// Longer paths than this do not occur; the cap keeps log lines bounded.
const MAX_CWD_BYTES: usize = 4096;

pub fn record_hook(payload: &[u8], start: &Path) -> Result<()> {
    record_scoped_hook(payload, start, false)
}

/// The Lua plugin that sends Maki's tool calls here, shaped as Claude Code
/// hook payloads.
pub fn maki_plugin(global: bool) -> String {
    let plugin = include_str!("maki.lua");
    if global {
        plugin
            .replace(
                "@FOLDER@",
                r"%APPDATA%\maki on Windows, ~/.config/maki elsewhere",
            )
            .replace("local GLOBAL = false", "local GLOBAL = true")
    } else {
        plugin.replace("@FOLDER@", "<project>/.maki")
    }
}

/// `global`: the hook covers every repository, so it records metadata only.
pub fn record_scoped_hook(payload: &[u8], start: &Path, global: bool) -> Result<()> {
    let v: Value = serde_json::from_slice(payload)?;
    let find_repo = |cwd: Option<&str>, event: &str| {
        // Claude Code runs both hooks; the project's own one wins.
        let repo = payload_repo(cwd, start, global)?;
        Ok(repo.filter(|repo| !(global && covered_locally(repo, event))))
    };
    record_event(&v, global, now_ms(), find_repo)
}

/// Records events from the Maki plugin: one JSON object per line, in order,
/// each with the time it happened in `ts_ms`. A line that cannot be recorded
/// does not affect the others.
pub fn record_maki_events(payload: &[u8], start: &Path, global: bool) {
    // Opening a repository starts Git, which would dominate a long batch.
    let mut opened: HashMap<Option<String>, Option<Repo>> = HashMap::new();
    for line in payload.split(|b| *b == b'\n') {
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let find_repo = |cwd: Option<&str>, _: &str| {
            let repo = opened
                .entry(cwd.map(str::to_owned))
                .or_insert_with(|| payload_repo(cwd, start, global).ok().flatten());
            Ok(repo.clone())
        };
        let now = now_ms();
        // Lua numbers are floats and may be written as such.
        let ts_ms = v["ts_ms"].as_f64().map_or(now, |ts| now.min(ts as u64));
        let _ = record_event(&v, global, ts_ms, find_repo);
    }
}

fn record_event(
    v: &Value,
    global: bool,
    ts_ms: u64,
    find_repo: impl FnOnce(Option<&str>, &str) -> Result<Option<Repo>>,
) -> Result<()> {
    if std::env::var_os("SAW_RACE_CHILD").is_some() {
        return Ok(());
    }
    let Some(event) = v["hook_event_name"].as_str().filter(|s| EVENTS.contains(s)) else {
        return Ok(());
    };
    let session = v["session_id"]
        .as_str()
        .filter(|s| valid_session(s))
        .ok_or_else(|| Error::Operational("invalid session".into()))?;
    let is_tool = matches!(event, "PreToolUse" | "PostToolUse" | "PostToolUseFailure");
    let tool = v["tool_name"].as_str().unwrap_or_default();
    if is_tool && tool.is_empty() {
        return Err(Error::Operational("missing tool".into()));
    }
    let Some(repo) = find_repo(v["cwd"].as_str(), event)? else {
        return Ok(());
    };
    let mut mode = RecordingMode::for_repo(&repo);
    if global {
        mode = mode.min(RecordingMode::Metadata);
    }
    if mode == RecordingMode::Off {
        return Ok(());
    }
    // `_lock` is declared before the writer so it is released after it.
    let (dir, _lock) = lock_activity_dir(&repo)?;
    let path = dir.join(format!("{session}.jsonl"));
    let fresh = event == "SessionStart" && !path.try_exists().unwrap_or(true);
    let mut w = if fresh {
        Writer::create_new(&path)
    } else {
        Writer::append_to(&path)
    }
    .map_err(|e| Error::io("opening activity file", e))?;
    let lifecycle = lifecycle_of(v, event, session, &repo, ts_ms);
    if is_tool {
        let mut entry = tool_entry(v, &lifecycle, tool, mode);
        if !entry.input.is_null() {
            entry.root = Some(repo.root().to_string_lossy().into_owned());
            entry.cwd = base_of_relative_path(v["cwd"].as_str(), tool, &entry.input);
        }
        let mut record = serde_json::to_value(entry)?;
        record["event"] = json!(event);
        record["session_id"] = json!(session);
        w.write(&record);
    } else {
        w.write_marker(&lifecycle);
        if fresh && w.dropped == 0 {
            write_owner_marker(&dir, session)?;
        }
    }
    Ok(())
}

/// The repository this payload should be recorded in, or `None` when it
/// belongs somewhere else.
fn payload_repo(cwd: Option<&str>, start: &Path, global: bool) -> Result<Option<Repo>> {
    match Repo::open(start) {
        Ok(repo) => {
            if let Some(cwd) = cwd {
                let cwd = Path::new(cwd);
                let same = if cwd.is_absolute() {
                    cwd == repo.root() || Repo::open(cwd).is_ok_and(|r| r.root() == repo.root())
                } else {
                    !global
                };
                if !same {
                    return Ok(None);
                }
            }
            Ok(Some(repo))
        }
        Err(e) if !global => match cwd {
            Some(cwd) => Repo::open(Path::new(cwd)).map(Some),
            None => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// Whether the global hook should stay silent because the project's own hook
/// records this event. Settings that cannot be read or understood count as
/// covering it, so nothing is recorded twice.
fn covered_locally(repo: &Repo, event: &str) -> bool {
    let local = repo.root().join(".claude").join("settings.local.json");
    match settings_bytes(&local) {
        Ok(None) => false,
        Ok(Some(bytes)) => {
            let covered = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|root| scan(&root, HOOK_COMMAND))
                .map(|(_, _, events)| events);
            covered.is_none_or(|events| events.contains(&event))
        }
        Err(_) => true,
    }
}

/// Creates the activity directory and locks it, refusing to continue while a
/// retention recovery is pending.
fn lock_activity_dir(repo: &Repo) -> Result<(PathBuf, Lock)> {
    let dir = activity_dir(repo);
    for path in [repo.saw_dir(), &dir] {
        check_path(path, true).map_err(|e| Error::io("checking activity directory", e))?;
    }
    fs::create_dir_all(&dir).map_err(|e| Error::io("creating activity directory", e))?;
    check_path(&dir.join("lock"), false).map_err(|e| Error::io("checking activity lock", e))?;
    let lock = Lock::acquire(&dir)?;
    crate::retention::ensure_no_pending(&dir)
        .map_err(|e| Error::io("pending activity recovery", e))?;
    Ok((dir, lock))
}

fn lifecycle_of(v: &Value, event: &str, session: &str, repo: &Repo, ts_ms: u64) -> Lifecycle {
    Lifecycle {
        v: 2,
        event: event.into(),
        session_id: session.into(),
        ts_ms,
        agent_id: v["agent_id"].as_str().and_then(identifier),
        agent_type: v["agent_type"].as_str().and_then(agent_name),
        guard_id: crate::guard::current_guard_id(repo),
        untyped: (event == "SubagentStop").then(|| match &v["agent_type"] {
            Value::Null => true,
            Value::String(s) => s.is_empty(),
            _ => false,
        }),
    }
}

/// The entry for one of the three tool events.
fn tool_entry(v: &Value, lifecycle: &Lifecycle, tool: &str, mode: RecordingMode) -> Entry {
    let event = lifecycle.event.as_str();
    let failed = event == "PostToolUseFailure";
    let state = match event {
        "PreToolUse" => "running",
        "PostToolUse" => "success",
        _ if v["is_interrupt"] == true => "interrupted",
        _ => "failed",
    };
    let launched =
        (event == "PostToolUse" && matches!(tool, "Agent" | "Task")).then(|| &v["tool_response"]);
    Entry {
        v: 2,
        ts_ms: lifecycle.ts_ms,
        tool: clean_tool(tool),
        input: mode.input(tool, &v["tool_input"]),
        ok: (event != "PreToolUse").then_some(!failed),
        duration_ms: v["duration_ms"].as_u64(),
        error: v["error"]
            .as_str()
            .filter(|_| failed && mode == RecordingMode::Full)
            .map(|e| truncate_utf8(e, MAX_ERROR_BYTES).to_owned()),
        subagent: lifecycle.agent_id.is_some(),
        state: Some(state.into()),
        call_id: v["tool_use_id"].as_str().and_then(identifier),
        agent_id: lifecycle.agent_id.clone(),
        agent_type: lifecycle.agent_type.clone(),
        guard_id: lifecycle.guard_id.clone(),
        // Only these two identifiers are read from `tool_response`
        // (ADR 0008); the subagent's output is never stored.
        launched_agent: launched
            .and_then(|r| r["agentId"].as_str())
            .and_then(identifier),
        launch: launched
            .and_then(|r| r["status"].as_str())
            .filter(|s| matches!(*s, "completed" | "async_launched"))
            .map(str::to_owned),
        parent_call: None,
        root: None,
        cwd: None,
    }
}

/// The payload's `cwd`, kept only when a relative path cannot be read without
/// it.
fn base_of_relative_path(cwd: Option<&str>, tool: &str, input: &Value) -> Option<String> {
    let relative = file_calls(tool, input)
        .into_iter()
        .filter_map(|(_, path)| path)
        .any(|path| !Path::new(path).has_root());
    cwd.filter(|_| relative)
        .map(|cwd| truncate_utf8(cwd, MAX_CWD_BYTES).to_owned())
}

fn write_owner_marker(dir: &Path, session: &str) -> Result<()> {
    let mut marker = open_options(true)
        .open(dir.join(format!("{session}.owner")))
        .map_err(|e| Error::io("creating owner marker", e))?;
    marker
        .write_all(session.as_bytes())
        .map_err(|e| Error::io("writing owner marker", e))
}
