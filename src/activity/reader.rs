//! Reading activity files back, tolerating damaged or foreign lines.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde_json::Value;

use super::hook::Lifecycle;
use super::model::Entry;
use super::{EVENTS, MAX_PENDING, READ_LIMIT, agent_name, identifier, valid_session};
use crate::error::{Error, Result};

/// Drops a value read back from a log when it fails the rule it was written with.
fn revalidate(value: &mut Option<String>, rule: fn(&str) -> Option<String>) {
    *value = value.as_deref().and_then(rule);
}

/// Tolerant: bad lines are counted, not fatal.
pub fn load(path: &Path) -> Result<(Vec<Entry>, usize)> {
    let log = read_log(path, None, READ_LIMIT)?;
    Ok((log.entries, log.bad))
}

#[derive(Default)]
pub(super) struct Log {
    pub(super) entries: Vec<Entry>,
    pub(super) lifecycle: Vec<Lifecycle>,
    pub(super) bad: usize,
    pub(super) ended: Option<u64>,
}

pub(super) fn read_log(path: &Path, session: Option<&str>, limit: u64) -> Result<Log> {
    use std::io::Read;
    let file = fs::File::open(path).map_err(|e| Error::io("opening activity file", e))?;
    let mut data = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut data)
        .map_err(|e| Error::io("reading activity file", e))?;
    if data.len() as u64 > limit {
        return Ok(Log {
            bad: 1,
            ..Log::default()
        });
    }
    let mut log = Log::default();
    let mut calls = HashMap::new();
    let mut open = 0usize;
    // Subagent markers are folded per agent ID. Claude Code also fires
    // SubagentStop for its own internal agents (prompt suggestions, `/btw`)
    // with an empty agent type and no SubagentStart; those are not this
    // session's subagents (hooks reference, verified against E21/E22).
    let mut kinds: HashMap<String, String> = HashMap::new();
    let mut started: std::collections::HashSet<String> = Default::default();
    let mut stopped: std::collections::HashSet<String> = Default::default();
    for line in data
        .split(|b| *b == b'\n')
        .filter(|l| !l.iter().all(u8::is_ascii_whitespace))
    {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            log.bad += 1;
            continue;
        };
        match value["v"].as_u64() {
            Some(1) => {}
            Some(2) => {
                let Some(event) = value["event"].as_str() else {
                    log.bad += 1;
                    continue;
                };
                if !EVENTS.contains(&event) {
                    continue;
                }
                if !value["session_id"]
                    .as_str()
                    .is_some_and(|id| valid_session(id) && session.is_none_or(|s| s == id))
                {
                    log.bad += 1;
                    continue;
                }
                if !matches!(event, "PreToolUse" | "PostToolUse" | "PostToolUseFailure") {
                    let Ok(mut mark) = serde_json::from_value::<Lifecycle>(value) else {
                        log.bad += 1;
                        continue;
                    };
                    revalidate(&mut mark.agent_id, identifier);
                    revalidate(&mut mark.agent_type, agent_name);
                    revalidate(&mut mark.guard_id, identifier);
                    if mark.event == "SessionEnd" {
                        log.ended = Some(mark.ts_ms);
                        for item in &mut log.entries {
                            if item.state.as_deref() == Some("running") {
                                item.state = Some("unknown".into());
                            }
                        }
                    }
                    if mark.event == "SessionStart" {
                        log.ended = None;
                    }
                    if let (Some(id), Some(kind)) = (&mark.agent_id, &mark.agent_type) {
                        kinds.entry(id.clone()).or_insert_with(|| kind.clone());
                    }
                    let repeated = match (mark.event.as_str(), &mark.agent_id) {
                        ("SubagentStart", Some(id)) => !started.insert(id.clone()),
                        ("SubagentStop", Some(id)) => {
                            // Older logs lack `untyped`; there a missing type is
                            // the best evidence available.
                            let untyped = mark.untyped.unwrap_or(mark.agent_type.is_none());
                            let internal = untyped && !started.contains(id);
                            internal || stopped.contains(id)
                        }
                        ("SubagentStop", None) => {
                            started.iter().all(|id| stopped.contains(id))
                                && log.lifecycle.iter().any(|m| m.event == "SubagentStop")
                        }
                        _ => false,
                    };
                    if repeated {
                        continue;
                    }
                    if let ("SubagentStop", Some(id)) = (mark.event.as_str(), &mark.agent_id) {
                        stopped.insert(id.clone());
                    }
                    log.lifecycle.push(mark);
                    continue;
                }
            }
            Some(_) => continue,
            None => {
                log.bad += 1;
                continue;
            }
        }
        let Ok(mut e) = serde_json::from_value::<Entry>(value) else {
            log.bad += 1;
            continue;
        };
        // The file may have been edited or written by another version: apply
        // the same rules the writers use before anything is keyed or shown.
        revalidate(&mut e.call_id, identifier);
        revalidate(&mut e.agent_id, identifier);
        revalidate(&mut e.guard_id, identifier);
        revalidate(&mut e.launched_agent, identifier);
        revalidate(&mut e.parent_call, identifier);
        revalidate(&mut e.agent_type, agent_name);
        if e.launch
            .as_deref()
            .is_some_and(|s| !matches!(s, "completed" | "async_launched"))
        {
            e.launch = None;
        }
        if let Some(id) = &e.call_id {
            let key = (e.guard_id.clone(), e.agent_id.clone(), id.clone());
            if let Some(index) = calls.get(&key).copied() {
                let old: &mut Entry = &mut log.entries[index];
                if old.tool != e.tool
                    || old.state.as_deref() == Some("conflict")
                    || (old.ok.is_some() && e.ok.is_some() && old.state != e.state)
                {
                    old.ok = None;
                    old.state = Some("conflict".into());
                    continue;
                }
                if (old.state.as_deref() == Some("running") && e.state != old.state)
                    || (old.ok.is_none() && e.ok.is_some())
                {
                    if old.state.as_deref() == Some("running") {
                        open = open.saturating_sub(1);
                    }
                    if e.duration_ms.is_none() && e.ok.is_some() {
                        e.duration_ms = e.ts_ms.checked_sub(old.ts_ms);
                    }
                    e.ts_ms = old.ts_ms.min(e.ts_ms);
                    if e.agent_type.is_none() {
                        e.agent_type = old.agent_type.take();
                    }
                    *old = e;
                }
                continue;
            }
            if e.state.as_deref() == Some("running") {
                if open >= MAX_PENDING {
                    log.bad += 1;
                    continue;
                }
                open += 1;
            }
            calls.insert(key, log.entries.len());
        }
        log.entries.push(e);
    }
    for e in &mut log.entries {
        if e.agent_type.is_none()
            && let Some(id) = &e.agent_id
        {
            e.agent_type = kinds.get(id).cloned();
        }
        if e.state.as_deref() == Some("running") && (log.ended.is_some() || e.call_id.is_none()) {
            e.state = Some("unknown".into());
        }
    }
    Ok(log)
}

pub(super) fn check_path(path: &Path, directory: bool) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m)
            if !crate::doctor::is_link(&m)
                && (if directory { m.is_dir() } else { m.is_file() }) =>
        {
            Ok(())
        }
        Ok(_) => Err(std::io::Error::other("unexpected file type or link")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

pub(super) fn read_dir_sorted(dir: &Path) -> Result<Vec<fs::DirEntry>> {
    if check_path(dir, true).is_err() {
        return Ok(Vec::new());
    }
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io("reading activity directory", e)),
    };
    let mut v: Vec<_> = rd
        .collect::<std::io::Result<_>>()
        .map_err(|e| Error::io("reading activity directory", e))?;
    v.sort_by_key(|e| e.file_name());
    Ok(v)
}
