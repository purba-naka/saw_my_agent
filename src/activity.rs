//! What an agent did: one JSON line per tool call, with the call's input.
//!
//! This is deliberately more detailed than the rest of the run record, and
//! inputs can contain secrets (a command line, file contents being written).
//! It is local only (under `.git/saw`), size-capped, and tool *outputs* and
//! conversation text are never stored.

mod hook;
mod model;
mod reader;
mod sessions;
mod settings;
mod text;
mod tools;
mod writer;

#[cfg(test)]
mod tests;

pub use hook::{Lifecycle, maki_plugin, record_hook, record_maki_events, record_scoped_hook};
pub use model::{Entry, IDENTIFYING_FIELDS, RecordingMode, cap_input, now_ms};
pub use reader::load;
pub use sessions::{Session, Source, activity_dir, discover, discover_matching};
pub use settings::{
    HOOK_COMMAND, HookChange, HookStatus, change_global_hook, change_hook, hook_config, hook_status,
};
pub use text::{describe, format_duration, render_text, summary};
pub use tools::{
    batched, canonical, file_calls, file_path, hidden_calls, is_mcp, launches, mcp_parts,
    mcp_server,
};
pub use writer::{Recorder, Writer};

/// One tool input is kept whole up to this size; larger ones keep a preview.
pub const MAX_INPUT_BYTES: usize = 16 * 1024;
const PREVIEW_BYTES: usize = 2 * 1024;
/// Stop writing to a single activity file after this many bytes.
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PENDING: usize = 10_000;
const MARKER_RESERVE: u64 = 64 * 1024;
const READ_LIMIT: u64 = MAX_FILE_BYTES + MARKER_RESERVE;

/// Longest session ID, agent ID or agent kind accepted.
const MAX_ID_BYTES: usize = 128;

const EVENTS: [&str; 7] = [
    "SessionStart",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "SubagentStart",
    "SubagentStop",
    "SessionEnd",
];

fn valid_session(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_ID_BYTES
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Agent kinds may be plugin-scoped (`plugin:reviewer`), so `:` and `.` are allowed.
fn agent_name(name: &str) -> Option<String> {
    (!name.is_empty()
        && name.len() <= MAX_ID_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.')))
    .then(|| name.to_owned())
}

fn identifier(id: &str) -> Option<String> {
    (!id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    .then(|| id.to_owned())
}
