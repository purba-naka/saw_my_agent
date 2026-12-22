//! Reading activity files back, tolerating damaged or foreign lines.

use std::collections::{HashMap, HashSet};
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
    let Some(data) = read_within(path, limit)? else {
        return Ok(Log {
            bad: 1,
            ..Log::default()
        });
    };
    let mut reading = Reading::default();
    for line in data
        .split(|b| *b == b'\n')
        .filter(|l| !l.iter().all(u8::is_ascii_whitespace))
    {
        reading.add_line(line, session);
    }
    Ok(reading.finish())
}

/// `None` when the file is larger than `limit`.
fn read_within(path: &Path, limit: u64) -> Result<Option<Vec<u8>>> {
    use std::io::Read;
    let file = fs::File::open(path).map_err(|e| Error::io("opening activity file", e))?;
    let mut data = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut data)
        .map_err(|e| Error::io("reading activity file", e))?;
    Ok((data.len() as u64 <= limit).then_some(data))
}

/// What one non-blank log line holds, before its fields are decoded.
enum Line {
    Call(Value),
    Marker(Value),
    /// A newer version or an event we do not record: skipped, not counted.
    Ignored,
    Bad,
}

/// `session` is the one the file is named after, when it is a hook log.
fn classify(line: &[u8], session: Option<&str>) -> Line {
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return Line::Bad;
    };
    match value["v"].as_u64() {
        Some(1) => Line::Call(value),
        Some(2) => {
            let Some(event) = value["event"].as_str() else {
                return Line::Bad;
            };
            if !EVENTS.contains(&event) {
                return Line::Ignored;
            }
            if !value["session_id"]
                .as_str()
                .is_some_and(|id| valid_session(id) && session.is_none_or(|s| s == id))
            {
                return Line::Bad;
            }
            if matches!(event, "PreToolUse" | "PostToolUse" | "PostToolUseFailure") {
                Line::Call(value)
            } else {
                Line::Marker(value)
            }
        }
        Some(_) => Line::Ignored,
        None => Line::Bad,
    }
}

/// The log being built, plus what is needed to fold later lines into it.
#[derive(Default)]
struct Reading {
    log: Log,
    /// (guard, agent, call ID) to the call's position in `log.entries`.
    calls: HashMap<(Option<String>, Option<String>, String), usize>,
    /// Calls still running, capped at `MAX_PENDING`.
    open: usize,
    // Subagent markers are folded per agent ID. Claude Code also fires
    // SubagentStop for its own internal agents (prompt suggestions, `/btw`)
    // with an empty agent type and no SubagentStart; those are not this
    // session's subagents (hooks reference, verified against E21/E22).
    kinds: HashMap<String, String>,
    started: HashSet<String>,
    stopped: HashSet<String>,
}

impl Reading {
    fn add_line(&mut self, line: &[u8], session: Option<&str>) {
        match classify(line, session) {
            Line::Call(value) => match serde_json::from_value::<Entry>(value) {
                Ok(entry) => self.add_call(entry),
                Err(_) => self.log.bad += 1,
            },
            Line::Marker(value) => match serde_json::from_value::<Lifecycle>(value) {
                Ok(mark) => self.add_marker(mark),
                Err(_) => self.log.bad += 1,
            },
            Line::Ignored => {}
            Line::Bad => self.log.bad += 1,
        }
    }

    fn add_marker(&mut self, mut mark: Lifecycle) {
        revalidate(&mut mark.agent_id, identifier);
        revalidate(&mut mark.agent_type, agent_name);
        revalidate(&mut mark.guard_id, identifier);
        if mark.event == "SessionEnd" {
            self.end_session(mark.ts_ms);
        }
        if mark.event == "SessionStart" {
            self.log.ended = None;
        }
        if let (Some(id), Some(kind)) = (&mark.agent_id, &mark.agent_type) {
            self.kinds.entry(id.clone()).or_insert_with(|| kind.clone());
        }
        if self.is_repeated(&mark) {
            return;
        }
        if let ("SubagentStop", Some(id)) = (mark.event.as_str(), &mark.agent_id) {
            self.stopped.insert(id.clone());
        }
        self.log.lifecycle.push(mark);
    }

    fn end_session(&mut self, ts_ms: u64) {
        self.log.ended = Some(ts_ms);
        for item in &mut self.log.entries {
            if item.state.as_deref() == Some("running") {
                item.state = Some("unknown".into());
            }
        }
    }

    /// Whether a subagent marker adds nothing and should be dropped. Also
    /// remembers each SubagentStart.
    fn is_repeated(&mut self, mark: &Lifecycle) -> bool {
        match (mark.event.as_str(), &mark.agent_id) {
            ("SubagentStart", Some(id)) => !self.started.insert(id.clone()),
            ("SubagentStop", Some(id)) => {
                // Older logs lack `untyped`; there a missing type is
                // the best evidence available.
                let untyped = mark.untyped.unwrap_or(mark.agent_type.is_none());
                let internal = untyped && !self.started.contains(id);
                internal || self.stopped.contains(id)
            }
            ("SubagentStop", None) => {
                self.started.iter().all(|id| self.stopped.contains(id))
                    && self.log.lifecycle.iter().any(|m| m.event == "SubagentStop")
            }
            _ => false,
        }
    }

    /// Adds a call, or folds it into an earlier line about the same call.
    fn add_call(&mut self, mut e: Entry) {
        revalidate_entry(&mut e);
        if let Some(id) = &e.call_id {
            let key = (e.guard_id.clone(), e.agent_id.clone(), id.clone());
            if let Some(index) = self.calls.get(&key).copied() {
                self.merge_call(index, e);
                return;
            }
            if e.state.as_deref() == Some("running") {
                if self.open >= MAX_PENDING {
                    self.log.bad += 1;
                    return;
                }
                self.open += 1;
            }
            self.calls.insert(key, self.log.entries.len());
        }
        self.log.entries.push(e);
    }

    fn merge_call(&mut self, index: usize, mut e: Entry) {
        let old = &mut self.log.entries[index];
        if old.tool != e.tool
            || old.state.as_deref() == Some("conflict")
            || (old.ok.is_some() && e.ok.is_some() && old.state != e.state)
        {
            old.ok = None;
            old.state = Some("conflict".into());
            return;
        }
        if (old.state.as_deref() == Some("running") && e.state != old.state)
            || (old.ok.is_none() && e.ok.is_some())
        {
            if old.state.as_deref() == Some("running") {
                self.open = self.open.saturating_sub(1);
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
    }

    /// Fills in what is only known once every line has been read.
    fn finish(mut self) -> Log {
        for e in &mut self.log.entries {
            if e.agent_type.is_none()
                && let Some(id) = &e.agent_id
            {
                e.agent_type = self.kinds.get(id).cloned();
            }
            if e.state.as_deref() == Some("running")
                && (self.log.ended.is_some() || e.call_id.is_none())
            {
                e.state = Some("unknown".into());
            }
        }
        self.log
    }
}

/// The file may have been edited or written by another version: apply the
/// same rules the writers use before anything is keyed or shown.
fn revalidate_entry(e: &mut Entry) {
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
