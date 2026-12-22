//! One recorded tool call, and how much of its input is kept.

use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::reader::check_path;
use super::{MAX_INPUT_BYTES, PREVIEW_BYTES};
use crate::store::Repo;

/// A tool name is cut to this many bytes, then sanitized to this many
/// characters of output (escapes make it longer).
const MAX_TOOL_NAME_BYTES: usize = 200;
const MAX_TOOL_NAME_CHARS: usize = 400;
/// The `recording-mode` file holds one short word.
const MAX_MODE_BYTES: u64 = 64;
/// Top-level string fields a truncated input also keeps, so a large call can
/// still be identified (ADR 0009). Never add content-bearing fields such as
/// `content`, `old_string` or `prompt`.
pub const IDENTIFYING_FIELDS: [&str; 6] = [
    "file_path",
    "notebook_path",
    "command",
    "pattern",
    "url",
    "description",
];
/// Limits for one kept field, in JSON-escaped bytes without the quotes.
const FULL_FIELD_BYTES: usize = 2 * 1024;
const PREVIEW_FIELD_BYTES: usize = 512;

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
    /// Hook calls with a recorded input: the checkout the call ran in, so its
    /// paths are still understood from another linked worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// Hook calls with a relative file path: the directory it is relative to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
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
pub(super) fn clean_tool(name: &str) -> String {
    crate::error::sanitize_diagnostic(
        truncate_utf8(name, MAX_TOOL_NAME_BYTES),
        MAX_TOOL_NAME_CHARS,
    )
}

pub(super) fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// The longest prefix of `s` that takes at most `max` bytes once JSON-escaped.
/// Counting raw bytes would let control characters grow sixfold on disk.
fn truncate_escaped(s: &str, max: usize) -> &str {
    let mut used = 0;
    for (start, c) in s.char_indices() {
        used += match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\0'..='\u{1f}' => 6,
            _ => c.len_utf8(),
        };
        if used > max {
            return &s[..start];
        }
    }
    s
}

/// `description` labels an agent launch, but other tools (MCP issue trackers
/// and the like) put body text in it.
fn keeps(tool: &str, key: &str) -> bool {
    key != "description" || matches!(tool, "Agent" | "Task")
}

/// Keeps small inputs as they are; replaces huge ones with a marker, a
/// preview and the identifying fields so one giant `Write` cannot fill the disk.
pub fn cap_input(tool: &str, input: Value) -> Value {
    bounded_input(tool, input, MAX_INPUT_BYTES, FULL_FIELD_BYTES)
}

fn bounded_input(tool: &str, input: Value, limit: usize, field_limit: usize) -> Value {
    let text = input.to_string();
    if text.len() <= limit {
        return input;
    }
    let mut capped = json!({
        "_truncated": true,
        "_bytes": text.len(),
        "preview": truncate_utf8(&text, PREVIEW_BYTES),
    });
    for key in IDENTIFYING_FIELDS
        .into_iter()
        .filter(|key| keeps(tool, key))
    {
        if let Some(value) = input[key].as_str() {
            capped[key] = truncate_escaped(value, field_limit).into();
        }
    }
    capped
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
                match file.take(MAX_MODE_BYTES + 1).read_to_string(&mut text) {
                    Ok(n) if n as u64 <= MAX_MODE_BYTES => Self::parse(&text),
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

    pub(super) fn input(self, tool: &str, value: &Value) -> Value {
        match self {
            Self::Off | Self::Metadata => Value::Null,
            Self::Preview => bounded_input(tool, value.clone(), PREVIEW_BYTES, PREVIEW_FIELD_BYTES),
            Self::Full => cap_input(tool, value.clone()),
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
