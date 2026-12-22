//! What an agent did: one JSON line per tool call, with the call's input.
//!
//! This is deliberately more detailed than the rest of the run record, and
//! inputs can contain secrets (a command line, file contents being written).
//! It is local only (under `.git/saw`), size-capped, and tool *outputs* and
//! conversation text are never stored.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::store::Repo;

/// One tool input is kept whole up to this size; larger ones keep a preview.
pub const MAX_INPUT_BYTES: usize = 16 * 1024;
const PREVIEW_BYTES: usize = 2 * 1024;
/// Stop writing to a single activity file after this many bytes.
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PENDING: usize = 10_000;
const MARKER_RESERVE: u64 = 64 * 1024;
const READ_LIMIT: u64 = MAX_FILE_BYTES + MARKER_RESERVE;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Subagent kind such as `general-purpose`, when the agent reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_id: Option<String>,
    /// Agent calls only: the subagent run this call launched
    /// (`tool_response.agentId`, equal to that subagent's `agent_id`, E22).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched_agent: Option<String>,
    /// Agent calls only: `completed` or `async_launched` (background).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<String>,
    /// Race streams only: the Agent call a subagent call belongs to
    /// (`parent_tool_use_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call: Option<String>,
    pub v: u32,
    pub ts_ms: u64,
    pub tool: String,
    pub input: Value,
    /// `None` when the outcome is not known (e.g. the stream ended first).
    #[serde(default)]
    pub ok: Option<bool>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub subagent: bool,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Tool names come from the agent; keep them short and printable.
fn clean_tool(name: &str) -> String {
    crate::error::sanitize_diagnostic(truncate_utf8(name, 200), 400)
}

fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Keeps small inputs as they are; replaces huge ones with a marker and a
/// preview so one giant `Write` cannot fill the disk.
pub fn cap_input(input: Value) -> Value {
    bounded_input(input, MAX_INPUT_BYTES)
}

fn bounded_input(input: Value, limit: usize) -> Value {
    let text = input.to_string();
    if text.len() <= limit {
        return input;
    }
    json!({
        "_truncated": true,
        "_bytes": text.len(),
        "preview": truncate_utf8(&text, PREVIEW_BYTES),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RecordingMode {
    Off,
    Metadata,
    Preview,
    Full,
}

impl RecordingMode {
    fn parse(value: &str) -> Self {
        match value.trim() {
            "full" => Self::Full,
            "preview" => Self::Preview,
            "metadata" => Self::Metadata,
            _ => Self::Off,
        }
    }

    pub fn for_repo(repo: &Repo) -> Self {
        use std::io::Read;
        let dir = repo.saw_dir();
        let path = dir.join("recording-mode");
        if check_path(dir, true)
            .and_then(|_| check_path(&path, false))
            .is_err()
        {
            return Self::Off;
        }
        let mode = match fs::File::open(path) {
            Ok(file) => {
                let mut text = String::new();
                match file.take(65).read_to_string(&mut text) {
                    Ok(n) if n <= 64 => Self::parse(&text),
                    _ => Self::Off,
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::Full,
            Err(_) => Self::Off,
        };
        match std::env::var("SAW_RECORDING_MODE") {
            Ok(value) => mode.min(Self::parse(&value)),
            Err(std::env::VarError::NotPresent) => mode,
            Err(_) => Self::Off,
        }
    }

    fn input(self, value: &Value) -> Value {
        match self {
            Self::Off | Self::Metadata => Value::Null,
            Self::Preview => bounded_input(value.clone(), PREVIEW_BYTES),
            Self::Full => cap_input(value.clone()),
        }
    }
}

pub fn is_mcp(tool: &str) -> bool {
    tool.starts_with("mcp__")
}

/// `mcp__github__create_issue` -> `github`.
pub fn mcp_server(tool: &str) -> Option<&str> {
    tool.strip_prefix("mcp__")?.split("__").next()
}

/// Appends entries to one file, with a size cap. Never fails the caller's
/// real work: after the cap or a write error it just counts what it dropped.
pub struct Writer {
    file: fs::File,
    bytes: u64,
    pub dropped: u64,
}

impl Writer {
    pub fn create_new(path: &Path) -> std::io::Result<Writer> {
        Ok(Writer {
            file: open_options(true).open(path)?,
            bytes: 0,
            dropped: 0,
        })
    }

    pub fn append_to(path: &Path) -> std::io::Result<Writer> {
        check_path(path, false)?;
        let file = open_options(false).open(path)?;
        let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Writer {
            file,
            bytes,
            dropped: 0,
        })
    }

    pub fn write(&mut self, entry: &impl Serialize) {
        self.write_within(entry, MAX_FILE_BYTES);
    }

    /// Lifecycle markers may use a small reserve so a full log still records
    /// how the session ended.
    pub fn write_marker(&mut self, entry: &impl Serialize) {
        self.write_within(entry, MAX_FILE_BYTES + MARKER_RESERVE);
    }

    fn write_within(&mut self, entry: &impl Serialize, cap: u64) {
        let Ok(mut line) = serde_json::to_vec(entry) else {
            self.dropped += 1;
            return;
        };
        line.push(b'\n');
        if self.bytes + line.len() as u64 > cap {
            self.dropped += 1;
            return;
        }
        // One write call per line so concurrent appenders interleave by line.
        if self.file.write_all(&line).is_ok() {
            self.bytes += line.len() as u64;
        } else {
            self.dropped += 1;
        }
    }
}

fn open_options(create_new: bool) -> fs::OpenOptions {
    let mut o = fs::OpenOptions::new();
    if create_new {
        o.write(true).create_new(true);
    } else {
        o.append(true).create(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o
}

/// Turns a stream-json conversation into entries: a `tool_use` is held until
/// its `tool_result` reports success or error.
pub struct Recorder {
    mode: RecordingMode,
    writer: Writer,
    pending: HashMap<String, (Entry, Instant)>,
}

impl Recorder {
    pub fn new(writer: Writer) -> Recorder {
        Recorder {
            mode: RecordingMode::Full,
            writer,
            pending: HashMap::new(),
        }
    }

    pub fn create(path: &Path, mode: RecordingMode) -> Option<Self> {
        if mode == RecordingMode::Off {
            return None;
        }
        let mut recorder = Self::new(Writer::create_new(path).ok()?);
        recorder.mode = mode;
        Some(recorder)
    }

    /// `subagent` is whether the stream's `parent_tool_use_id` was non-null;
    /// `parent` is that ID when it is a string. They are separate because an
    /// unusable ID must not turn a subagent call into a main-agent one.
    pub fn tool_use(
        &mut self,
        id: &str,
        name: &str,
        input: &Value,
        subagent: bool,
        parent: Option<&str>,
    ) {
        if self.pending.len() >= MAX_PENDING || id.is_empty() {
            self.writer.dropped += 1;
            return;
        }
        let entry = Entry {
            state: Some("running".into()),
            call_id: identifier(id),
            agent_id: None,
            agent_type: None,
            guard_id: None,
            v: 1,
            ts_ms: now_ms(),
            tool: clean_tool(name),
            input: self.mode.input(input),
            ok: None,
            duration_ms: None,
            error: None,
            subagent,
            parent_call: parent.and_then(identifier),
            ..Entry::default()
        };
        if self.pending.contains_key(id) {
            return;
        }
        if entry.call_id.is_some() {
            self.writer.write(&entry);
        }
        self.pending.insert(id.to_string(), (entry, Instant::now()));
    }

    pub fn tool_result(&mut self, id: &str, is_error: bool) {
        if let Some((mut entry, started)) = self.pending.remove(id) {
            entry.ok = Some(!is_error);
            entry.state = Some(if is_error { "failed" } else { "success" }.into());
            entry.duration_ms = Some(started.elapsed().as_millis() as u64);
            self.writer.write(&entry);
        }
    }

    /// Calls still waiting for a result keep `ok: None` (unknown).
    pub fn finish(&mut self) {
        let mut rest: Vec<_> = self.pending.drain().map(|(_, (e, _))| e).collect();
        rest.sort_by_key(|e| e.ts_ms);
        for mut e in rest {
            e.state = Some("unknown".into());
            self.writer.write(&e);
        }
    }
}

fn valid_session(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub fn activity_dir(repo: &Repo) -> PathBuf {
    repo.saw_dir().join("activity")
}

const EVENTS: [&str; 7] = [
    "SessionStart",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "SubagentStart",
    "SubagentStop",
    "SessionEnd",
];

/// Agent kinds may be plugin-scoped (`plugin:reviewer`), so `:` and `.` are allowed.
fn agent_name(name: &str) -> Option<String> {
    (!name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.')))
    .then(|| name.to_owned())
}

fn identifier(id: &str) -> Option<String> {
    (!id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    .then(|| id.to_owned())
}

/// Drops a value read back from a log when it fails the rule it was written with.
fn revalidate(value: &mut Option<String>, rule: fn(&str) -> Option<String>) {
    *value = value.as_deref().and_then(rule);
}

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
    untyped: Option<bool>,
}

pub fn record_hook(payload: &[u8], start: &Path) -> Result<()> {
    record_scoped_hook(payload, start, false)
}

pub fn record_scoped_hook(payload: &[u8], start: &Path, global: bool) -> Result<()> {
    if std::env::var_os("SAW_RACE_CHILD").is_some() {
        return Ok(());
    }
    let v: Value = serde_json::from_slice(payload)?;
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
    let cwd = v["cwd"].as_str();
    let repo = match Repo::open(start) {
        Ok(repo) => {
            if let Some(cwd) = cwd {
                let cwd = Path::new(cwd);
                let same = if cwd.is_absolute() {
                    cwd == repo.root() || Repo::open(cwd).is_ok_and(|r| r.root() == repo.root())
                } else {
                    !global
                };
                if !same {
                    return Ok(());
                }
            }
            repo
        }
        Err(e) if !global => match cwd {
            Some(cwd) => Repo::open(Path::new(cwd))?,
            None => return Err(e),
        },
        Err(e) => return Err(e),
    };
    if global {
        let local = repo.root().join(".claude").join("settings.local.json");
        match settings_bytes(&local) {
            Ok(None) => {}
            Ok(Some(bytes)) => {
                let covered = serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .and_then(|root| scan(&root, HOOK_COMMAND))
                    .map(|(_, _, events)| events);
                if covered.is_none_or(|events| events.contains(&event)) {
                    return Ok(());
                }
            }
            Err(_) => return Ok(()),
        }
    }
    let mut mode = RecordingMode::for_repo(&repo);
    if global {
        mode = mode.min(RecordingMode::Metadata);
    }
    if mode == RecordingMode::Off {
        return Ok(());
    }
    let dir = activity_dir(&repo);
    for path in [repo.saw_dir(), &dir] {
        check_path(path, true).map_err(|e| Error::io("checking activity directory", e))?;
    }
    fs::create_dir_all(&dir).map_err(|e| Error::io("creating activity directory", e))?;
    check_path(&dir.join("lock"), false).map_err(|e| Error::io("checking activity lock", e))?;
    let _lock = crate::lock::Lock::acquire(&dir)?;
    crate::retention::ensure_no_pending(&dir)
        .map_err(|e| Error::io("pending activity recovery", e))?;
    let path = dir.join(format!("{session}.jsonl"));
    let fresh = event == "SessionStart" && !path.try_exists().unwrap_or(true);
    let mut w = if fresh {
        Writer::create_new(&path)
    } else {
        Writer::append_to(&path)
    }
    .map_err(|e| Error::io("opening activity file", e))?;
    let lifecycle = Lifecycle {
        v: 2,
        event: event.into(),
        session_id: session.into(),
        ts_ms: now_ms(),
        agent_id: v["agent_id"].as_str().and_then(identifier),
        agent_type: v["agent_type"].as_str().and_then(agent_name),
        guard_id: crate::guard::current_guard_id(&repo),
        untyped: (event == "SubagentStop").then(|| match &v["agent_type"] {
            Value::Null => true,
            Value::String(s) => s.is_empty(),
            _ => false,
        }),
    };
    if is_tool {
        let failed = event == "PostToolUseFailure";
        let state = match event {
            "PreToolUse" => "running",
            "PostToolUse" => "success",
            _ if v["is_interrupt"] == true => "interrupted",
            _ => "failed",
        };
        let launched = (event == "PostToolUse" && matches!(tool, "Agent" | "Task"))
            .then(|| &v["tool_response"]);
        let entry = Entry {
            v: 2,
            ts_ms: lifecycle.ts_ms,
            tool: clean_tool(tool),
            input: mode.input(&v["tool_input"]),
            ok: (event != "PreToolUse").then_some(!failed),
            duration_ms: v["duration_ms"].as_u64(),
            error: v["error"]
                .as_str()
                .filter(|_| failed && mode == RecordingMode::Full)
                .map(|e| truncate_utf8(e, 2000).to_owned()),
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
        };
        let mut record = serde_json::to_value(entry)?;
        record["event"] = json!(event);
        record["session_id"] = json!(session);
        w.write(&record);
    } else {
        w.write_marker(&lifecycle);
        if fresh && w.dropped == 0 {
            let mut marker = open_options(true)
                .open(dir.join(format!("{session}.owner")))
                .map_err(|e| Error::io("creating owner marker", e))?;
            marker
                .write_all(session.as_bytes())
                .map_err(|e| Error::io("writing owner marker", e))?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Interactive or any Claude Code session reporting through the hook.
    Hook,
    /// A `race` attempt, read from the agent's stream.
    Race,
    /// A `guard` run with no hook records: only its file changes are known.
    Guard,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Session {
    pub source: Source,
    /// `hook <session-id>` or `race <run-id>/<n>`.
    pub label: String,
    pub started_ms: u64,
    pub ended_ms: Option<u64>,
    pub lifecycle: Vec<Lifecycle>,
    pub entries: Vec<Entry>,
    /// Lines that could not be read (corrupt or from a newer version).
    pub unreadable_lines: usize,
}

/// Tolerant: bad lines are counted, not fatal.
pub fn load(path: &Path) -> Result<(Vec<Entry>, usize)> {
    let log = read_log(path, None, READ_LIMIT)?;
    Ok((log.entries, log.bad))
}

#[derive(Default)]
struct Log {
    entries: Vec<Entry>,
    lifecycle: Vec<Lifecycle>,
    bad: usize,
    ended: Option<u64>,
}

fn read_log(path: &Path, session: Option<&str>, limit: u64) -> Result<Log> {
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

fn check_path(path: &Path, directory: bool) -> std::io::Result<()> {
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

fn read_dir_sorted(dir: &Path) -> Result<Vec<fs::DirEntry>> {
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

/// All recorded sessions, newest first. Symlinked files are skipped.
pub fn discover(repo: &Repo) -> Result<Vec<Session>> {
    discover_matching(repo, None)
}

pub fn discover_matching(repo: &Repo, filter: Option<&str>) -> Result<Vec<Session>> {
    let filter = filter.map(str::to_lowercase);
    check_path(repo.saw_dir(), true).map_err(|e| Error::io("checking storage", e))?;
    let mut out = Vec::new();
    let mut candidates = Vec::new();
    let mut push = |source, label: String, path: PathBuf| -> Result<()> {
        let meta =
            fs::symlink_metadata(&path).map_err(|e| Error::io("reading activity file", e))?;
        if !meta.is_file() || crate::doctor::is_link(&meta) {
            return Ok(());
        }
        if filter
            .as_ref()
            .is_none_or(|q| label.to_lowercase().contains(q))
        {
            candidates.push((meta.modified().ok(), source, label, path, meta.len()));
        }
        Ok(())
    };
    for e in read_dir_sorted(&activity_dir(repo))? {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(id) = name.strip_suffix(".jsonl").filter(|i| valid_session(i)) {
            push(Source::Hook, format!("hook {id}"), e.path())?;
        }
    }
    for run in read_dir_sorted(&repo.saw_dir().join("runs"))? {
        let run_id = run.file_name().to_string_lossy().into_owned();
        if !crate::race::valid_run_id(&run_id) {
            continue;
        }
        for attempt in read_dir_sorted(&run.path())? {
            let n = attempt.file_name().to_string_lossy().into_owned();
            if n.parse::<u32>().is_err() || check_path(&attempt.path(), true).is_err() {
                continue;
            }
            let file = attempt.path().join("activity.jsonl");
            if file.exists() {
                push(Source::Race, format!("race {run_id}/{n}"), file)?;
            }
        }
    }
    candidates.sort_by_key(|c| std::cmp::Reverse(c.0));
    let mut remaining = 64 * 1024 * 1024u64;
    let mut loaded = HashSet::new();
    for (_, source, label, path, size) in candidates {
        let log = if size > remaining || size > READ_LIMIT {
            Log {
                bad: 1,
                ..Log::default()
            }
        } else {
            remaining -= size;
            read_log(&path, label.strip_prefix("hook "), size)?
        };
        // An empty result may be a file that grew past `size` while being
        // read; leave it to the guard scan below.
        if !log.entries.is_empty() || !log.lifecycle.is_empty() {
            loaded.insert(path);
        }
        let started_ms = log
            .entries
            .iter()
            .map(|e| e.ts_ms)
            .chain(log.lifecycle.iter().map(|m| m.ts_ms))
            .min()
            .unwrap_or(0);
        out.push(Session {
            source,
            label,
            started_ms,
            ended_ms: log.ended,
            lifecycle: log.lifecycle,
            entries: log.entries,
            unreadable_lines: log.bad,
        });
    }
    let mut referenced: HashSet<String> = out.iter().flat_map(crate::changes::guard_ids).collect();
    referenced.extend(unloaded_hook_guards(repo, &loaded));
    out.extend(guard_sessions(repo, &referenced, filter.as_deref()));
    out.sort_by(|a, b| b.started_ms.cmp(&a.started_ms).then(a.label.cmp(&b.label)));
    Ok(out)
}

/// Guard IDs named by hook logs that were not loaded above (filtered out, over
/// the read budget or the per-file limit), so their guards are not listed as
/// guard-only runs. Each file is scanned up to the per-file read limit; a
/// file that cannot be opened contributes nothing, and logs already moved
/// away by retention are not seen at all.
fn unloaded_hook_guards(repo: &Repo, loaded: &HashSet<PathBuf>) -> HashSet<String> {
    let mut ids = HashSet::new();
    let Ok(files) = read_dir_sorted(&activity_dir(repo)) else {
        return ids;
    };
    for e in files {
        let path = e.path();
        let name = e.file_name();
        let is_log = name
            .to_str()
            .and_then(|n| n.strip_suffix(".jsonl"))
            .is_some_and(valid_session);
        if is_log && !loaded.contains(&path) && check_path(&path, false).is_ok() {
            scan_guard_ids(&path, &mut ids);
        }
    }
    ids
}

fn scan_guard_ids(path: &Path, ids: &mut HashSet<String>) {
    use std::io::Read;
    #[derive(Deserialize)]
    struct GuardRef {
        #[serde(default)]
        guard_id: Option<String>,
    }
    // Cheap pre-filter; the parse below reads only the top-level key, so a
    // `guard_id` inside a tool input does not count.
    const KEY: &[u8] = b"\"guard_id\"";
    let Ok(file) = fs::File::open(path) else {
        return;
    };
    let mut data = Vec::new();
    if file.take(READ_LIMIT).read_to_end(&mut data).is_err() {
        return;
    }
    for line in data.split(|b| *b == b'\n') {
        if !line.windows(KEY.len()).any(|w| w == KEY) {
            continue;
        }
        if let Ok(GuardRef { guard_id: Some(id) }) = serde_json::from_slice(line)
            && let Some(id) = identifier(&id)
        {
            ids.insert(id);
        }
    }
}

/// Guards that no hook log points to, e.g. `guard -- codex` or a Claude run
/// without the hook. They carry no calls, only file changes. Manifests are
/// not read here (this runs on every browser refresh); an unreadable one is
/// explained by `changes::for_session` when the session is opened.
fn guard_sessions(repo: &Repo, referenced: &HashSet<String>, filter: Option<&str>) -> Vec<Session> {
    crate::guard::guard_ids(repo)
        .into_iter()
        .filter(|id| !referenced.contains(id))
        .map(|id| format!("guard {id}"))
        .filter(|label| filter.is_none_or(|q| label.to_lowercase().contains(q)))
        .map(|label| {
            let id = &label["guard ".len()..];
            Session {
                source: Source::Guard,
                // `g<nanoseconds>` is the guard's start time.
                started_ms: id[1..]
                    .parse::<u128>()
                    .map_or(0, |n| (n / 1_000_000) as u64),
                ended_ms: None,
                lifecycle: Vec::new(),
                entries: Vec::new(),
                unreadable_lines: 0,
                label,
            }
        })
        .collect()
}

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

pub const HOOK_COMMAND: &str = "saw-my-agent hook";
const GLOBAL_COMMAND: &str = "saw-my-agent hook --global";

#[derive(Serialize)]
pub struct HookStatus {
    pub local: &'static str,
    pub global: &'static str,
}

pub fn hook_status(start: &Path) -> HookStatus {
    let local = Repo::open(start)
        .ok()
        .map(|repo| repo.root().join(".claude"));
    let global = global_dir();
    HookStatus {
        local: local.map_or("unavailable", |dir| {
            inspect_settings(&dir, "settings.local.json", HOOK_COMMAND)
        }),
        global: global.map_or("unavailable", |dir| {
            inspect_settings(&dir, "settings.json", GLOBAL_COMMAND)
        }),
    }
}

fn global_dir() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) => Some(PathBuf::from(dir)).filter(|p| p.is_absolute()),
        None => std::env::home_dir().map(|home| home.join(".claude")),
    }
}

fn inspect_settings(dir: &Path, name: &str, command: &str) -> &'static str {
    let bytes = match settings_bytes(&dir.join(name)) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return "absent",
        Err(_) => return "invalid",
    };
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|root| hook_coverage(&root, command))
        .unwrap_or("invalid")
}

type Scan = (bool, bool, Vec<&'static str>);

/// Own-command found, other-scope command found, events fully covered.
fn scan(root: &Value, command: &str) -> Option<Scan> {
    let Some(hooks) = root.as_object()?.get("hooks") else {
        return Some((false, false, Vec::new()));
    };
    let hooks = hooks.as_object()?;
    let (mut found, mut other, mut covered) = (false, false, Vec::new());
    for event in EVENTS {
        let Some(groups) = hooks.get(event) else {
            continue;
        };
        let mut complete = false;
        for group in groups.as_array()? {
            let unrestricted = match group.get("matcher") {
                None => true,
                Some(m) => matches!(m.as_str()?, "" | "*"),
            };
            for handler in group.get("hooks")?.as_array()? {
                if handler.get("type")?.as_str()? != "command" {
                    continue;
                }
                let cmd = handler.get("command")?.as_str()?;
                if cmd == command {
                    found = true;
                    complete |= unrestricted && handler.get("if").is_none();
                } else if matches!(cmd, HOOK_COMMAND | GLOBAL_COMMAND) {
                    other = true;
                }
            }
        }
        if complete {
            covered.push(event);
        }
    }
    Some((found, other, covered))
}

fn hook_coverage(root: &Value, command: &str) -> Option<&'static str> {
    let (found, other, covered) = scan(root, command)?;
    Some(if !found {
        if other { "wrong_scope" } else { "absent" }
    } else if covered.len() == EVENTS.len()
        && root.get("disableAllHooks") != Some(&Value::Bool(true))
    {
        "installed"
    } else {
        "partial"
    })
}

/// The Claude Code settings that make every tool call reach `saw-my-agent hook`.
pub fn hook_config(global: bool) -> Value {
    scoped_config(if global { GLOBAL_COMMAND } else { HOOK_COMMAND })
}

fn scoped_config(command: &str) -> Value {
    let entry = json!([{ "hooks": [{ "type": "command", "command": command }] }]);
    let mut config = json!({"hooks":{}});
    for event in EVENTS {
        config["hooks"][event] = entry.clone();
    }
    config
}

#[derive(Debug, Serialize)]
pub struct HookChange {
    pub changed: usize,
    pub applied: bool,
    pub backup: Option<PathBuf>,
}

fn settings_error(what: &str) -> Error {
    Error::Operational(format!("Claude settings: {what}"))
}

fn edit_hooks(root: &mut Value, uninstall: bool, command: &str) -> Result<usize> {
    hook_coverage(root, command).ok_or_else(|| settings_error("invalid hook structure"))?;
    let config = scoped_config(command);
    let mut changed = 0;
    for event in EVENTS {
        let canonical = &config["hooks"][event][0];
        if uninstall && root["hooks"].get(event).is_none() {
            continue;
        }
        if root.get("hooks").is_none() {
            root["hooks"] = json!({});
        }
        if root["hooks"].get(event).is_none() {
            root["hooks"][event] = json!([]);
        }
        let list = root["hooks"][event]
            .as_array_mut()
            .ok_or_else(|| settings_error("invalid event list"))?;
        let mut present = false;
        for group in list.iter() {
            for handler in group["hooks"]
                .as_array()
                .ok_or_else(|| settings_error("invalid group"))?
            {
                if handler["command"] != command {
                    if matches!(
                        handler["command"].as_str(),
                        Some(HOOK_COMMAND | GLOBAL_COMMAND)
                    ) {
                        return Err(settings_error(
                            "hook belongs to another scope; review manually",
                        ));
                    }
                    continue;
                }
                if handler != &canonical["hooks"][0]
                    || group.as_object().is_none_or(|obj| obj.len() != 1)
                    || present
                {
                    return Err(settings_error(
                        "customized or duplicate saw-my-agent hook; review manually",
                    ));
                }
                present = true;
            }
        }
        if uninstall && present {
            list.retain_mut(|group| {
                if group == canonical {
                    return false;
                }
                if let Some(handlers) = group["hooks"].as_array_mut() {
                    handlers.retain(|h| h != &canonical["hooks"][0]);
                }
                true
            });
            if list.is_empty() {
                root["hooks"].as_object_mut().unwrap().remove(event);
            }
            changed += 1;
        } else if !uninstall && !present {
            list.push(canonical.clone());
            changed += 1;
        }
    }
    if uninstall && changed > 0 && root["hooks"].as_object().is_some_and(|map| map.is_empty()) {
        root.as_object_mut().unwrap().remove("hooks");
    }
    Ok(changed)
}

fn settings_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    use std::io::Read;
    let dir = path
        .parent()
        .ok_or_else(|| settings_error("missing parent"))?;
    check_path(dir, true)
        .and_then(|_| check_path(path, false))
        .map_err(|e| settings_error(&e.to_string()))?;
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io("opening Claude settings", e)),
    };
    let mut data = Vec::new();
    file.take(1024 * 1024 + 1)
        .read_to_end(&mut data)
        .map_err(|e| Error::io("reading Claude settings", e))?;
    if data.len() > 1024 * 1024 {
        return Err(settings_error("file exceeds 1 MiB"));
    }
    Ok(Some(data))
}

fn replace_settings(path: &Path, original: Option<&[u8]>, data: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| settings_error("missing parent"))?;
    if data.len() > 1024 * 1024 {
        return Err(settings_error("updated file exceeds 1 MiB"));
    }
    fs::create_dir_all(dir).map_err(|e| Error::io("creating Claude directory", e))?;
    check_path(dir, true).map_err(|e| settings_error(&e.to_string()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .map_err(|e| Error::io("staging Claude settings", e))?;
    tmp.write_all(data)
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|e| Error::io("writing Claude settings", e))?;
    if settings_bytes(path)?.as_deref() != original {
        return Err(settings_error("file changed during update; retry"));
    }
    if original.is_some() {
        let permissions = fs::symlink_metadata(path)
            .map_err(|e| Error::io("checking settings permissions", e))?
            .permissions();
        if permissions.readonly() {
            return Err(settings_error("file is read-only"));
        }
        tmp.as_file()
            .set_permissions(permissions)
            .map_err(|e| Error::io("preserving settings permissions", e))?;
        tmp.persist(path)
    } else {
        tmp.persist_noclobber(path)
    }
    .map_err(|e| Error::io("replacing Claude settings", e.error))?;
    Ok(())
}

pub fn change_hook(repo: &Repo, uninstall: bool, apply: bool) -> Result<HookChange> {
    let path = repo.root().join(".claude/settings.local.json");
    change_settings(&path, repo.saw_dir(), HOOK_COMMAND, uninstall, apply)
}

pub fn change_global_hook(uninstall: bool, apply: bool) -> Result<HookChange> {
    let dir = global_dir()
        .ok_or_else(|| settings_error("missing absolute Claude configuration directory"))?;
    for parent in dir.ancestors() {
        check_path(parent, true).map_err(|e| settings_error(&e.to_string()))?;
    }
    change_settings(
        &dir.join("settings.json"),
        &dir.join("saw-my-agent"),
        GLOBAL_COMMAND,
        uninstall,
        apply,
    )
}

fn change_settings(
    path: &Path,
    saw: &Path,
    command: &str,
    uninstall: bool,
    apply: bool,
) -> Result<HookChange> {
    let original = settings_bytes(path)?;
    let mut root = match &original {
        Some(bytes) => serde_json::from_slice(bytes).map_err(|_| settings_error("invalid JSON"))?,
        None => json!({}),
    };
    let changed = edit_hooks(&mut root, uninstall, command)?;
    let mut report = HookChange {
        changed,
        applied: false,
        backup: None,
    };
    if !apply || changed == 0 {
        return Ok(report);
    }
    check_path(saw, true)
        .and_then(|_| check_path(&saw.join("lock"), false))
        .map_err(|e| settings_error(&e.to_string()))?;
    let _lock = crate::lock::Lock::acquire(saw)?;
    if let Some(bytes) = &original {
        let mut backup = tempfile::Builder::new()
            .prefix("claude-settings-")
            .suffix(".bak")
            .tempfile_in(saw)
            .map_err(|e| Error::io("creating settings backup", e))?;
        backup
            .write_all(bytes)
            .and_then(|_| backup.as_file().sync_all())
            .map_err(|e| Error::io("writing settings backup", e))?;
        report.backup = Some(
            backup
                .keep()
                .map_err(|e| Error::io("saving settings backup", e.error))?
                .1,
        );
    }
    let mut data = serde_json::to_vec_pretty(&root)?;
    data.push(b'\n');
    replace_settings(path, original.as_deref(), &data)?;
    report.applied = true;
    Ok(report)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_utf8_does_not_hide_valid_calls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activity.jsonl");
        fs::write(
            &path,
            b"\xff\n{\"v\":1,\"ts_ms\":1,\"tool\":\"Read\",\"input\":{},\"subagent\":false}\n",
        )
        .unwrap();
        let (calls, bad) = load(&path).unwrap();
        assert_eq!((calls.len(), bad), (1, 1));
    }

    #[cfg(unix)]
    #[test]
    fn linked_settings_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), dir.path().join(".claude")).unwrap();
        assert!(settings_bytes(&dir.path().join(".claude/settings.local.json")).is_err());
        assert!(!other.path().join("settings.local.json").exists());
    }

    fn entry(tool: &str, input: Value) -> Entry {
        Entry {
            state: None,
            call_id: None,
            agent_id: None,
            agent_type: None,
            guard_id: None,
            v: 1,
            ts_ms: 1,
            tool: tool.into(),
            input,
            ok: Some(true),
            duration_ms: Some(5),
            error: None,
            subagent: false,
            ..Entry::default()
        }
    }

    #[test]
    fn huge_inputs_keep_a_preview_and_small_ones_stay_whole() {
        let small = json!({"command": "ls"});
        assert_eq!(cap_input(small.clone()), small);
        let big = json!({"content": "é".repeat(MAX_INPUT_BYTES)});
        let capped = cap_input(big);
        assert_eq!(capped["_truncated"], true);
        assert!(capped["preview"].as_str().unwrap().len() <= PREVIEW_BYTES);
        assert!(capped["_bytes"].as_u64().unwrap() > MAX_INPUT_BYTES as u64);
    }

    #[test]
    fn recorder_pairs_results_and_keeps_unfinished_calls_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let mut r = Recorder::new(Writer::create_new(&path).unwrap());
        r.tool_use("t1", "Bash", &json!({"command": "npm test"}), false, None);
        r.tool_use(
            "t2",
            "Edit",
            &json!({"file_path": "a.js"}),
            true,
            Some("t9"),
        );
        r.tool_use("t3", "mcp__github__create_issue", &json!({}), false, None);
        r.tool_result("t1", false);
        r.tool_result("t2", true);
        r.tool_result("unknown-id", false);
        r.finish();
        let (entries, bad) = load(&path).unwrap();
        assert_eq!(bad, 0);
        assert_eq!(entries.len(), 3);
        assert_eq!(
            (entries[0].tool.as_str(), entries[0].ok),
            ("Bash", Some(true))
        );
        assert_eq!(
            (entries[1].tool.as_str(), entries[1].ok),
            ("Edit", Some(false))
        );
        assert!(entries[1].subagent);
        assert_eq!(entries[2].ok, None, "no result seen: unknown, not success");
        assert_eq!(mcp_server(&entries[2].tool), Some("github"));
        assert!(is_mcp(&entries[2].tool) && !is_mcp("Bash"));
    }

    #[test]
    fn repeated_subagent_stops_collapse_and_calls_learn_the_agent_kind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let line = |extra: Value| {
            let mut v = json!({"v": 2, "session_id": "s", "ts_ms": 1});
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            v.to_string() + "\n"
        };
        let text = [
            json!({"event": "SessionStart"}),
            json!({"event": "SubagentStart", "agent_id": "a1", "agent_type": "general-purpose"}),
            json!({"event": "PreToolUse", "tool": "Read", "input": null, "call_id": "c1", "agent_id": "a1", "subagent": true, "state": "running"}),
            json!({"event": "PostToolUse", "tool": "Read", "input": null, "call_id": "c1", "agent_id": "a1", "subagent": true, "state": "success", "ok": true}),
            json!({"event": "SubagentStop", "agent_id": "a1", "agent_type": "general-purpose"}),
            json!({"event": "SubagentStop", "agent_id": "a1"}),
            json!({"event": "SubagentStop"}),
            json!({"event": "SubagentStop", "agent_id": "internal1"}),
            json!({"event": "SubagentStop", "agent_id": "gap1", "agent_type": "Explore"}),
            json!({"event": "SessionEnd"}),
        ]
        .into_iter()
        .map(line)
        .collect::<String>();
        fs::write(&path, text).unwrap();
        let log = read_log(&path, Some("s"), READ_LIMIT).unwrap();
        let events: Vec<_> = log.lifecycle.iter().map(|m| m.event.as_str()).collect();
        assert_eq!(
            events,
            [
                "SessionStart",
                "SubagentStart",
                "SubagentStop",
                "SubagentStop",
                "SessionEnd"
            ],
            "internal agent stop dropped; a typed stop without a recorded start is kept"
        );
        assert_eq!(log.lifecycle[3].agent_id.as_deref(), Some("gap1"));
        assert_eq!(log.entries.len(), 1);
        assert_eq!(
            log.entries[0].agent_type.as_deref(),
            Some("general-purpose")
        );
        assert_eq!(log.entries[0].state.as_deref(), Some("success"));

        fs::write(&path, line(json!({"event": "SubagentStop"}))).unwrap();
        let alone = read_log(&path, Some("s"), READ_LIMIT).unwrap();
        assert_eq!(
            alone.lifecycle.len(),
            1,
            "a lone stop is evidence, not a duplicate"
        );
    }

    #[test]
    fn durations_and_agent_kinds_are_readable() {
        assert_eq!(format_duration(850), "850ms");
        assert_eq!(format_duration(3_500), "3.5s");
        assert_eq!(format_duration(132_000), "2m12s");
        assert_eq!(
            agent_name("my-plugin:reviewer").as_deref(),
            Some("my-plugin:reviewer")
        );
        assert_eq!(agent_name("two words"), None);
        assert_eq!(agent_name(""), None);
    }

    #[test]
    fn markers_use_a_small_reserve_beyond_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let mut w = Writer::create_new(&path).unwrap();
        w.bytes = MAX_FILE_BYTES;
        w.write(&json!({"v": 2}));
        assert_eq!(w.dropped, 1);
        w.write_marker(&json!({"v": 2, "event": "SessionEnd"}));
        assert_eq!(w.dropped, 1);
        w.bytes = READ_LIMIT;
        w.write_marker(&json!({"v": 2}));
        assert_eq!(w.dropped, 2);
    }

    #[test]
    fn unresolved_limit_does_not_count_finished_calls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let mut text = String::new();
        for i in 0..(MAX_PENDING + 5) {
            for state in ["running", "success"] {
                text.push_str(&format!(
                    "{{\"v\":2,\"event\":\"PostToolUse\",\"session_id\":\"s\",\"ts_ms\":1,\"tool\":\"Read\",\"input\":null,\"call_id\":\"c{i}\",\"state\":\"{state}\"}}\n"
                ));
            }
        }
        fs::write(&path, text).unwrap();
        let (entries, bad) = load(&path).unwrap();
        assert_eq!((entries.len(), bad), (MAX_PENDING + 5, 0));
    }

    #[test]
    fn writer_stops_at_the_cap_and_counts_drops() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = Writer::create_new(&dir.path().join("a.jsonl")).unwrap();
        w.bytes = MAX_FILE_BYTES - 10;
        w.write(&entry("Bash", json!({})));
        assert_eq!(w.dropped, 1);
        assert_eq!(w.bytes, MAX_FILE_BYTES - 10);
    }

    #[test]
    fn describe_names_the_target_and_escapes_controls() {
        assert_eq!(
            describe(&entry("Edit", json!({"file_path": "src/a.js"}))),
            "src/a.js"
        );
        let d = describe(&entry("Bash", json!({"command": "echo \u{1b}[31mx\n  y"})));
        assert!(!d.contains('\u{1b}') && !d.contains('\n'), "{d:?}");
        assert!(d.starts_with("echo "));
        let d = describe(&entry("mcp__x__y", json!({"q": 1})));
        assert_eq!(d, r#"{"q":1}"#);
    }

    #[test]
    fn summary_orders_by_count_then_name() {
        let es = [
            entry("Edit", json!({})),
            entry("Bash", json!({})),
            entry("Bash", json!({})),
        ];
        assert_eq!(summary(&es), [("Bash".into(), 2), ("Edit".into(), 1)]);
    }

    #[test]
    fn hook_payloads_are_recorded_and_other_events_ignored() {
        let t = crate::race::common::TempRepo::new();
        let repo = Repo::open(t.path()).unwrap();
        let ok = br#"{"session_id":"abc-1","cwd":"x","hook_event_name":"PostToolUse","tool_name":"Bash","tool_input":{"command":"node --version"},"tool_response":{"stdout":"SECRET-OUTPUT"},"duration_ms":268}"#;
        record_hook(ok, t.path()).unwrap();
        let fail = br#"{"session_id":"abc-1","hook_event_name":"PostToolUseFailure","tool_name":"Read","tool_input":{"file_path":"nope"},"error":"File does not exist","is_interrupt":false}"#;
        record_hook(fail, t.path()).unwrap();
        record_hook(
            br#"{"session_id":"abc-1","hook_event_name":"SessionStart"}"#,
            t.path(),
        )
        .unwrap();
        assert!(record_hook(b"not json", t.path()).is_err());
        assert!(
            record_hook(
                br#"{"session_id":"../x","hook_event_name":"PostToolUse","tool_name":"Bash"}"#,
                t.path()
            )
            .is_err()
        );

        let sessions = discover(&repo).unwrap();
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.label, "hook abc-1");
        assert_eq!(s.entries.len(), 2);
        assert_eq!(
            (s.entries[0].ok, s.entries[0].duration_ms),
            (Some(true), Some(268))
        );
        assert_eq!(s.entries[1].ok, Some(false));
        assert_eq!(s.entries[1].error.as_deref(), Some("File does not exist"));
        let raw = fs::read_to_string(activity_dir(&repo).join("abc-1.jsonl")).unwrap();
        assert!(
            !raw.contains("SECRET-OUTPUT"),
            "tool output must not be stored"
        );
    }

    #[test]
    fn hostile_tool_names_cannot_reach_the_terminal() {
        let t = crate::race::common::TempRepo::new();
        let repo = Repo::open(t.path()).unwrap();
        let evil = r#"{"session_id":"e","hook_event_name":"PostToolUse","tool_name":"Ba\u001b[2Jsh\u202e","tool_input":{}}"#;
        record_hook(evil.as_bytes(), t.path()).unwrap();
        let sessions = discover(&repo).unwrap();
        let tool = &sessions[0].entries[0].tool;
        assert!(
            !tool.contains('\u{1b}') && !tool.contains('\u{202e}'),
            "{tool:?}"
        );
        let text = render_text(&sessions, true, false);
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{202e}'),
            "{text:?}"
        );
    }

    #[test]
    fn corrupt_lines_are_counted_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.jsonl");
        let good = serde_json::to_string(&entry("Bash", json!({}))).unwrap();
        fs::write(&p, format!("{good}\n{{broken\n\n{good}\n")).unwrap();
        let (e, bad) = load(&p).unwrap();
        assert_eq!((e.len(), bad), (2, 1));
    }

    #[test]
    fn install_creates_merges_and_is_idempotent() {
        let dir = crate::race::common::TempRepo::new();
        let repo = Repo::open(dir.path()).unwrap();
        let path = dir.path().join(".claude/settings.local.json");
        assert!(change_hook(&repo, false, true).unwrap().applied);
        assert_eq!(change_hook(&repo, false, true).unwrap().changed, 0);
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v["hooks"]["PostToolUse"][0]["hooks"][0]["command"],
            HOOK_COMMAND
        );
        assert_eq!(
            v["hooks"]["PostToolUseFailure"].as_array().unwrap().len(),
            1
        );

        fs::write(
            &path,
            r#"{"permissions":{"allow":["Bash(ls)"]},"hooks":{"PostToolUse":[{"matcher":"Edit","hooks":[{"type":"command","command":"fmt.sh"}]}],"Stop":[]}}"#,
        )
        .unwrap();
        assert!(change_hook(&repo, false, true).unwrap().backup.is_some());
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v["permissions"]["allow"][0], "Bash(ls)",
            "other settings kept"
        );
        assert_eq!(v["hooks"]["Stop"], json!([]));
        let post = v["hooks"]["PostToolUse"].as_array().unwrap();
        assert_eq!(post.len(), 2, "existing hook kept, ours added");
        assert_eq!(post[0]["hooks"][0]["command"], "fmt.sh");
        assert_eq!(change_hook(&repo, false, true).unwrap().changed, 0);
    }

    #[test]
    fn uninstall_refuses_locked_or_readonly_settings() {
        let t = crate::race::common::TempRepo::new();
        let repo = Repo::open(t.path()).unwrap();
        change_hook(&repo, false, true).unwrap();
        let file = t.path().join(".claude/settings.local.json");
        let original = fs::read(&file).unwrap();
        let lock = crate::lock::Lock::acquire(repo.saw_dir()).unwrap();
        assert!(change_hook(&repo, true, true).is_err());
        drop(lock);
        let permissions = fs::metadata(&file).unwrap().permissions();
        let mut readonly = permissions.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&file, readonly).unwrap();
        let result = change_hook(&repo, true, true);
        fs::set_permissions(&file, permissions).unwrap();
        assert!(result.is_err());
        assert_eq!(fs::read(&file).unwrap(), original);
        let backup = change_hook(&repo, true, true).unwrap().backup.unwrap();
        let current = fs::read(&file).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&current).unwrap(),
            json!({})
        );
        replace_settings(&file, Some(&current), &fs::read(backup).unwrap()).unwrap();
        assert_eq!(fs::read(&file).unwrap(), original);
    }

    #[test]
    fn settings_replacement_rejects_concurrent_edits_and_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.local.json");
        fs::write(&path, b"newer").unwrap();
        assert!(replace_settings(&path, Some(b"old"), b"replacement").is_err());
        assert!(replace_settings(&path, None, b"replacement").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"newer");
        let mut config = hook_config(false);
        let groups = config["hooks"]["PostToolUse"].as_array_mut().unwrap();
        groups.push(groups[0].clone());
        assert!(edit_hooks(&mut config, true, HOOK_COMMAND).is_err());
    }

    #[test]
    fn install_refuses_unreadable_settings_and_leaves_them_alone() {
        let dir = crate::race::common::TempRepo::new();
        let repo = Repo::open(dir.path()).unwrap();
        let path = dir.path().join(".claude/settings.local.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for bad in [
            "{not json",
            "[1,2]",
            r#"{"hooks":[]}"#,
            r#"{"hooks":{"PostToolUse":{}}}"#,
        ] {
            fs::write(&path, bad).unwrap();
            assert!(
                matches!(change_hook(&repo, false, true), Err(Error::Operational(_))),
                "{bad}"
            );
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                bad,
                "file must not change"
            );
        }
    }

    #[test]
    fn text_outline_shows_calls_and_expands_inputs_safely() {
        let mut failing = entry("mcp__github__get_issue", json!({"n": 7}));
        failing.ok = Some(false);
        failing.error = Some("not found".into());
        let mut unknown = entry("Edit", json!({"file_path": "a.js", "old": "\u{1b}[31mx"}));
        unknown.ok = None;
        unknown.subagent = true;
        let s = Session {
            source: Source::Hook,
            label: "hook abc".into(),
            started_ms: 1_700_000_000_000,
            ended_ms: None,
            lifecycle: vec![],
            entries: vec![
                entry("Bash", json!({"command": "npm test"})),
                failing,
                unknown,
            ],
            unreadable_lines: 1,
        };
        let short = render_text(std::slice::from_ref(&s), false, false);
        assert!(
            short.contains("hook abc") && short.contains("3 call(s)"),
            "{short}"
        );
        assert!(
            short.contains("1 failed") && short.contains("1 unreadable"),
            "{short}"
        );
        assert!(short.contains("\u{2713} Bash  npm test"), "{short}");
        assert!(short.contains("\u{2717} mcp__github__get_issue"), "{short}");
        assert!(
            short.contains("? \u{21b3} Edit"),
            "unknown outcome and subagent marked: {short}"
        );
        assert!(
            !short.contains("\"n\": 7"),
            "pretty inputs only when expanded"
        );
        let long = render_text(std::slice::from_ref(&s), true, false);
        assert!(
            long.contains("error: not found") && long.contains("\"n\": 7"),
            "{long}"
        );
        assert!(
            !long.contains('\u{1b}'),
            "control characters must be escaped"
        );
        assert!(render_text(&[s], false, true).contains("\u{1b}[1mhook abc"));
    }

    fn hook_line(extra: Value) -> String {
        let mut v = json!({"v": 2, "session_id": "s", "ts_ms": 1});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v.to_string() + "\n"
    }

    /// V03-04: values read back from a log are re-validated, and the outline
    /// never slices inside a character or prints raw controls.
    #[test]
    fn hostile_log_values_are_dropped_and_rendering_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let call = |extra: Value| {
            let mut v = json!({"event": "PostToolUse", "tool": "Agent", "input": null, "state": "success", "ok": true});
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            hook_line(v)
        };
        let text = [
            call(json!({"call_id": "c1", "launched_agent": "a\u{e9}\u{e9}\u{e9}\u{e9}", "launch": "weird"})),
            call(json!({"call_id": "c2", "launched_agent": "x\u{1b}[2Jy", "parent_call": "p\u{1b}", "agent_id": "a\u{1b}", "agent_type": "t\u{1b}[31m", "guard_id": "g\u{1b}"})),
            call(json!({"call_id": "c\u{1b}3", "launched_agent": "ok_agent", "launch": "async_launched"})),
            hook_line(
                json!({"event": "SubagentStart", "agent_id": "a\u{1b}", "agent_type": "k\u{1b}", "guard_id": "g\u{e9}"}),
            ),
        ]
        .concat();
        fs::write(&path, text).unwrap();
        let log = read_log(&path, Some("s"), READ_LIMIT).unwrap();
        assert_eq!(log.entries.len(), 3);
        let (a, b, c) = (&log.entries[0], &log.entries[1], &log.entries[2]);
        assert_eq!(
            (a.launched_agent.as_deref(), a.launch.as_deref()),
            (None, None)
        );
        assert_eq!(
            (
                &b.launched_agent,
                &b.parent_call,
                &b.agent_id,
                &b.agent_type,
                &b.guard_id
            ),
            (&None, &None, &None, &None, &None)
        );
        assert_eq!(c.call_id, None);
        assert_eq!(c.launch.as_deref(), Some("async_launched"));
        let mark = &log.lifecycle[0];
        assert_eq!(
            (&mark.agent_id, &mark.agent_type, &mark.guard_id),
            (&None, &None, &None)
        );

        // Values that bypass `read_log` (e.g. built by another caller).
        let mut e = entry("Agent", Value::Null);
        e.launched_agent = Some("a\u{e9}\u{e9}\u{e9}\u{e9}".into());
        let mut evil = entry("Agent", Value::Null);
        evil.launched_agent = Some("\u{1b}[2J\u{1b}]0;x\u{7}".into());
        evil.agent_type = Some("\u{1b}[31m".into());
        let s = Session {
            source: Source::Hook,
            label: "hook \u{1b}[2J".into(),
            started_ms: 1,
            ended_ms: None,
            lifecycle: vec![],
            entries: vec![e, evil],
            unreadable_lines: 0,
        };
        let out = render_text(&[s], true, false);
        assert!(out.contains("subagent a\u{e9}\u{e9}\u{e9}\u{e9}"), "{out}");
        assert!(!out.contains('\u{1b}') && !out.contains('\u{7}'), "{out:?}");
    }

    /// V03-05 and V03-09: a guard named by any hook log is not listed as a
    /// guard-only run, whatever the filter; manifests are not read to list.
    #[test]
    fn guards_named_by_unloaded_hook_logs_stay_hidden() {
        let t = crate::race::common::TempRepo::new();
        t.write("base.txt", "x");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let run = |file: &str| {
            let cmd: Vec<String> = ["git", "config", &format!("--file={file}"), "a.b", "c"]
                .map(String::from)
                .to_vec();
            crate::guard::run(&repo, t.path(), &cmd).unwrap().guard_id
        };
        let linked = run("one.txt");
        let alone = run("two.txt");
        let dir = activity_dir(&repo);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("s1.jsonl"),
            hook_line(json!({"session_id": "s1", "event": "PostToolUse", "tool": "Read", "input": {"guard_id": alone}, "guard_id": linked})),
        )
        .unwrap();
        let guards = |filter| -> Vec<String> {
            discover_matching(&repo, filter)
                .unwrap()
                .into_iter()
                .filter(|s| s.source == Source::Guard)
                .map(|s| s.label)
                .collect()
        };
        let expected = vec![format!("guard {alone}")];
        assert_eq!(guards(None), expected);
        assert_eq!(
            guards(Some("guard")),
            expected,
            "a filtered-out hook log still claims its guard; a guard ID inside an input does not"
        );
        assert_eq!(guards(Some(&linked)), Vec::<String>::new());

        fs::write(
            repo.saw_dir()
                .join("guards")
                .join(&alone)
                .join("guard.json"),
            "{broken",
        )
        .unwrap();
        let listed = discover_matching(&repo, Some("guard")).unwrap();
        assert_eq!(
            listed[0].unreadable_lines, 0,
            "manifests are explained by changes::for_session"
        );
    }

    /// V03-11: only a stop whose raw type was missing or empty, with no start,
    /// is Claude Code's internal agent; a rejected type is still a subagent.
    #[test]
    fn rejected_agent_types_do_not_make_a_stop_internal() {
        let t = crate::race::common::TempRepo::new();
        let repo = Repo::open(t.path()).unwrap();
        let send = |payload: Value| {
            let mut v = json!({"session_id": "s"});
            v.as_object_mut()
                .unwrap()
                .extend(payload.as_object().unwrap().clone());
            record_hook(v.to_string().as_bytes(), t.path()).unwrap();
        };
        send(json!({"hook_event_name": "SessionStart"}));
        send(json!({"hook_event_name": "SubagentStop", "agent_id": "empty", "agent_type": ""}));
        send(json!({"hook_event_name": "SubagentStop", "agent_id": "missing"}));
        send(
            json!({"hook_event_name": "SubagentStop", "agent_id": "rejected", "agent_type": "two words"}),
        );
        let stops: Vec<_> = discover(&repo).unwrap()[0]
            .lifecycle
            .iter()
            .filter(|m| m.event == "SubagentStop")
            .map(|m| (m.agent_id.clone().unwrap(), m.agent_type.clone()))
            .collect();
        assert_eq!(stops, [("rejected".to_string(), None)]);

        // A dropped internal stop must not hide a later real stop of that ID.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let text = [
            json!({"event": "SubagentStop", "agent_id": "a1"}),
            json!({"event": "SubagentStart", "agent_id": "a1", "agent_type": "Explore"}),
            json!({"event": "SubagentStop", "agent_id": "a1", "agent_type": "Explore", "untyped": false}),
            json!({"event": "SubagentStop", "agent_id": "a1", "agent_type": "Explore", "untyped": false}),
        ]
        .into_iter()
        .map(hook_line)
        .collect::<String>();
        fs::write(&path, text).unwrap();
        let log = read_log(&path, Some("s"), READ_LIMIT).unwrap();
        let events: Vec<_> = log.lifecycle.iter().map(|m| m.event.as_str()).collect();
        assert_eq!(events, ["SubagentStart", "SubagentStop"]);
    }
}
