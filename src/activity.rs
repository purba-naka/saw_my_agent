//! What an agent did: one JSON line per tool call, with the call's input.
//!
//! This is deliberately more detailed than the rest of the run record, and
//! inputs can contain secrets (a command line, file contents being written).
//! It is local only (under `.git/saw`), size-capped, and tool *outputs* and
//! conversation text are never stored.

use std::collections::HashMap;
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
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
    let text = input.to_string();
    if text.len() <= MAX_INPUT_BYTES {
        return input;
    }
    json!({
        "_truncated": true,
        "_bytes": text.len(),
        "preview": truncate_utf8(&text, PREVIEW_BYTES),
    })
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

    pub fn write(&mut self, entry: &Entry) {
        let Ok(mut line) = serde_json::to_vec(entry) else {
            self.dropped += 1;
            return;
        };
        line.push(b'\n');
        if self.bytes + line.len() as u64 > MAX_FILE_BYTES {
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
    writer: Writer,
    pending: HashMap<String, (Entry, Instant)>,
}

impl Recorder {
    pub fn new(writer: Writer) -> Recorder {
        Recorder {
            writer,
            pending: HashMap::new(),
        }
    }

    pub fn tool_use(&mut self, id: &str, name: &str, input: &Value, subagent: bool) {
        if self.pending.len() >= MAX_PENDING || id.is_empty() {
            self.writer.dropped += 1;
            return;
        }
        let entry = Entry {
            v: 1,
            ts_ms: now_ms(),
            tool: clean_tool(name),
            input: cap_input(input.clone()),
            ok: None,
            duration_ms: None,
            error: None,
            subagent,
        };
        self.pending.insert(id.to_string(), (entry, Instant::now()));
    }

    pub fn tool_result(&mut self, id: &str, is_error: bool) {
        if let Some((mut entry, started)) = self.pending.remove(id) {
            entry.ok = Some(!is_error);
            entry.duration_ms = Some(started.elapsed().as_millis() as u64);
            self.writer.write(&entry);
        }
    }

    /// Calls still waiting for a result keep `ok: None` (unknown).
    pub fn finish(&mut self) {
        let mut rest: Vec<_> = self.pending.drain().map(|(_, (e, _))| e).collect();
        rest.sort_by_key(|e| e.ts_ms);
        for e in rest {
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

/// Handles one Claude Code `PostToolUse` / `PostToolUseFailure` hook payload.
/// Other events are ignored. Only the fields below are read; the tool's
/// response is never stored.
pub fn record_hook(payload: &[u8], start: &Path) -> Result<()> {
    let v: Value = serde_json::from_slice(payload)?;
    let failed = match v["hook_event_name"].as_str() {
        Some("PostToolUse") => false,
        Some("PostToolUseFailure") => true,
        _ => return Ok(()),
    };
    let session = v["session_id"].as_str().filter(|s| valid_session(s));
    let tool = v["tool_name"].as_str().filter(|t| !t.is_empty());
    let (Some(session), Some(tool)) = (session, tool) else {
        return Err(Error::Operational(
            "hook payload lacks session or tool".into(),
        ));
    };
    let repo = Repo::open(start).or_else(|e| match v["cwd"].as_str() {
        Some(cwd) => Repo::open(Path::new(cwd)),
        None => Err(e),
    })?;
    let dir = activity_dir(&repo);
    for path in [repo.saw_dir(), &dir] {
        check_path(path, true).map_err(|e| Error::io("checking activity directory", e))?;
    }
    fs::create_dir_all(&dir).map_err(|e| Error::io("creating activity directory", e))?;
    let entry = Entry {
        v: 1,
        ts_ms: now_ms(),
        tool: clean_tool(tool),
        input: cap_input(v["tool_input"].clone()),
        ok: Some(!failed),
        duration_ms: v["duration_ms"].as_u64(),
        error: v["error"]
            .as_str()
            .map(|e| truncate_utf8(e, 2000).to_string()),
        subagent: v["agent_id"].is_string(),
    };
    let mut w = Writer::append_to(&dir.join(format!("{session}.jsonl")))
        .map_err(|e| Error::io("opening activity file", e))?;
    w.write(&entry);
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Interactive or any Claude Code session reporting through the hook.
    Hook,
    /// A `race` attempt, read from the agent's stream.
    Race,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Session {
    pub source: Source,
    /// `hook <session-id>` or `race <run-id>/<n>`.
    pub label: String,
    pub started_ms: u64,
    pub entries: Vec<Entry>,
    /// Lines that could not be read (corrupt or from a newer version).
    pub unreadable_lines: usize,
}

/// Tolerant: bad lines are counted, not fatal.
pub fn load(path: &Path) -> Result<(Vec<Entry>, usize)> {
    use std::io::Read;
    let file = fs::File::open(path).map_err(|e| Error::io("opening activity file", e))?;
    let mut data = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|e| Error::io("reading activity file", e))?;
    if data.len() as u64 > MAX_FILE_BYTES {
        return Ok((Vec::new(), 1));
    }
    let mut entries = Vec::new();
    let mut bad = 0;
    for line in data
        .split(|b| *b == b'\n')
        .filter(|l| !l.iter().all(u8::is_ascii_whitespace))
    {
        match serde_json::from_slice::<Entry>(line) {
            Ok(e) => entries.push(e),
            Err(_) => bad += 1,
        }
    }
    Ok((entries, bad))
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
    check_path(repo.saw_dir(), true).map_err(|e| Error::io("checking storage", e))?;
    let mut out = Vec::new();
    let mut push = |source, label: String, path: PathBuf| -> Result<()> {
        let meta =
            fs::symlink_metadata(&path).map_err(|e| Error::io("reading activity file", e))?;
        if !meta.is_file() || crate::doctor::is_link(&meta) {
            return Ok(());
        }
        let (entries, unreadable_lines) = load(&path)?;
        let started_ms = entries.iter().map(|e| e.ts_ms).min().unwrap_or(0);
        out.push(Session {
            source,
            label,
            started_ms,
            entries,
            unreadable_lines,
        });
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
    out.sort_by(|a, b| b.started_ms.cmp(&a.started_ms).then(a.label.cmp(&b.label)));
    Ok(out)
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

/// The Claude Code settings that make every tool call reach `saw-my-agent hook`.
pub fn hook_config() -> Value {
    let entry = json!([{ "hooks": [{ "type": "command", "command": HOOK_COMMAND }] }]);
    json!({ "hooks": { "PostToolUse": entry, "PostToolUseFailure": entry } })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Install {
    Created,
    Updated,
    AlreadyInstalled,
}

fn settings_error(what: &str) -> Error {
    Error::Operational(format!(
        "Claude settings: {what}; add the hook by hand (saw-my-agent hook --print-config)"
    ))
}

/// Adds the hook to `<repo>/.claude/settings.local.json` (Claude Code's
/// per-user, not-shared project settings), keeping everything else in the
/// file. Refuses to touch a file it cannot parse. Writes atomically.
pub fn install_hook(repo_root: &Path) -> Result<Install> {
    let dir = repo_root.join(".claude");
    let path = dir.join("settings.local.json");
    check_path(&dir, true)
        .and_then(|_| check_path(&path, false))
        .map_err(|e| settings_error(&e.to_string()))?;
    let existed = path
        .try_exists()
        .map_err(|e| Error::io("checking Claude settings", e))?;
    let mut root: Value = if existed {
        let text =
            fs::read_to_string(&path).map_err(|e| Error::io("reading Claude settings", e))?;
        serde_json::from_str(&text)
            .map_err(|e| settings_error(&format!("{} is not valid JSON ({e})", path.display())))?
    } else {
        json!({})
    };
    let obj = root
        .as_object_mut()
        .ok_or_else(|| settings_error("the file is not a JSON object"))?;
    let hooks = obj
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| settings_error("\"hooks\" is not an object"))?;
    let mut changed = false;
    for event in ["PostToolUse", "PostToolUseFailure"] {
        let list = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| settings_error(&format!("\"{event}\" is not a list")))?;
        let present = list.iter().any(|m| {
            m["hooks"]
                .as_array()
                .is_some_and(|hs| hs.iter().any(|h| h["command"] == HOOK_COMMAND))
        });
        if !present {
            list.extend(
                hook_config()["hooks"][event]
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
            );
            changed = true;
        }
    }
    if !changed {
        return Ok(Install::AlreadyInstalled);
    }
    fs::create_dir_all(&dir).map_err(|e| Error::io("creating .claude", e))?;
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)
        .map_err(|e| Error::io("writing Claude settings", e))?;
    let mut text = serde_json::to_string_pretty(&root)?;
    text.push('\n');
    tmp.write_all(text.as_bytes())
        .map_err(|e| Error::io("writing Claude settings", e))?;
    tmp.persist(&path)
        .map_err(|e| Error::io("writing Claude settings", e.error))?;
    Ok(if existed {
        Install::Updated
    } else {
        Install::Created
    })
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
            paint(colour, style::BOLD, &s.label),
            when,
            s.entries.len(),
            top.join(" "),
            failed_note,
            unreadable,
        ));
        for e in &s.entries {
            let (mark, color) = match e.ok {
                Some(true) => ("\u{2713}", style::GREEN),
                Some(false) => ("\u{2717}", style::RED),
                None => ("?", style::YELLOW),
            };
            let time = crate::timefmt::utc(e.ts_ms / 1000);
            let time = time.get(11..19).unwrap_or("--:--:--");
            let shown_tool = crate::error::sanitize_diagnostic(&e.tool, 400);
            let tool = if is_mcp(&e.tool) {
                paint(colour, style::CYAN, &shown_tool)
            } else {
                shown_tool
            };
            out.push_str(&format!(
                "  {} {} {}{}  {}{}\n",
                paint(colour, style::DIM, time),
                paint(colour, color, mark),
                if e.subagent { "\u{21b3} " } else { "" },
                tool,
                describe(e),
                e.duration_ms.map_or(String::new(), |d| format!("  {d}ms")),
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
        assert!(install_hook(dir.path()).is_err());
        assert!(!other.path().join("settings.local.json").exists());
    }

    fn entry(tool: &str, input: Value) -> Entry {
        Entry {
            v: 1,
            ts_ms: 1,
            tool: tool.into(),
            input,
            ok: Some(true),
            duration_ms: Some(5),
            error: None,
            subagent: false,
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
        r.tool_use("t1", "Bash", &json!({"command": "npm test"}), false);
        r.tool_use("t2", "Edit", &json!({"file_path": "a.js"}), true);
        r.tool_use("t3", "mcp__github__create_issue", &json!({}), false);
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
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude/settings.local.json");
        assert_eq!(install_hook(dir.path()).unwrap(), Install::Created);
        assert_eq!(install_hook(dir.path()).unwrap(), Install::AlreadyInstalled);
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
        assert_eq!(install_hook(dir.path()).unwrap(), Install::Updated);
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v["permissions"]["allow"][0], "Bash(ls)",
            "other settings kept"
        );
        assert_eq!(v["hooks"]["Stop"], json!([]));
        let post = v["hooks"]["PostToolUse"].as_array().unwrap();
        assert_eq!(post.len(), 2, "existing hook kept, ours added");
        assert_eq!(post[0]["hooks"][0]["command"], "fmt.sh");
        assert_eq!(install_hook(dir.path()).unwrap(), Install::AlreadyInstalled);
    }

    #[test]
    fn install_refuses_unreadable_settings_and_leaves_them_alone() {
        let dir = tempfile::tempdir().unwrap();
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
                matches!(install_hook(dir.path()), Err(Error::Operational(_))),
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
}
