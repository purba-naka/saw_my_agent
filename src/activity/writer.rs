//! Appending to an activity file, and pairing stream events into entries.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use serde::Serialize;
use serde_json::Value;

use super::model::{Entry, RecordingMode, clean_tool, now_ms};
use super::reader::check_path;
use super::{MARKER_RESERVE, MAX_FILE_BYTES, MAX_PENDING, identifier};

/// Appends entries to one file, with a size cap. Never fails the caller's
/// real work: after the cap or a write error it just counts what it dropped.
pub struct Writer {
    file: fs::File,
    pub(super) bytes: u64,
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

pub(super) fn open_options(create_new: bool) -> fs::OpenOptions {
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
            input: self.mode.input(name, input),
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
