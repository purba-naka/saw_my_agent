//! Finding recorded sessions: hook logs, race attempts and unnamed guards.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::hook::Lifecycle;
use super::model::Entry;
use super::reader::{Log, check_path, read_dir_sorted, read_log};
use super::{MAX_FILE_BYTES, READ_LIMIT, identifier, valid_session};
use crate::error::{Error, Result};
use crate::store::Repo;

pub fn activity_dir(repo: &Repo) -> PathBuf {
    repo.saw_dir().join("activity")
}

/// Total log bytes one discovery reads, newest first.
const DISCOVERY_BUDGET: u64 = 64 * 1024 * 1024;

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
    /// The log reached its size limit, so later calls were not written.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub log_full: bool,
    /// Another hook session ran under one of the same guards, so the guard's
    /// file changes are not all this session's.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub shared_guard: bool,
    /// The log was over the read limit: nothing is known about its calls.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub not_loaded: bool,
}

/// A log this close to its cap may have dropped calls: no single line is
/// longer than this.
const LINE_ROOM: u64 = 64 * 1024;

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
    let mut remaining = DISCOVERY_BUDGET;
    let mut loaded = HashSet::new();
    for (_, source, label, path, size) in candidates {
        let not_loaded = size > remaining || size > READ_LIMIT;
        let log = if not_loaded {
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
            log_full: size + LINE_ROOM >= MAX_FILE_BYTES,
            shared_guard: false,
            not_loaded,
        });
    }
    let unloaded = unloaded_hook_guards(repo, &loaded);
    mark_shared_guards(&mut out, &unloaded);
    let mut referenced: HashSet<String> = out.iter().flat_map(crate::changes::guard_ids).collect();
    referenced.extend(unloaded);
    out.extend(guard_sessions(repo, &referenced, filter.as_deref()));
    out.sort_by(|a, b| b.started_ms.cmp(&a.started_ms).then(a.label.cmp(&b.label)));
    Ok(out)
}

fn mark_shared_guards(sessions: &mut [Session], unloaded: &HashSet<String>) {
    let mut uses: HashMap<String, usize> = HashMap::new();
    for id in sessions.iter().flat_map(crate::changes::guard_ids) {
        *uses.entry(id).or_default() += 1;
    }
    for session in sessions {
        session.shared_guard = crate::changes::guard_ids(session)
            .iter()
            .any(|id| uses[id] > 1 || unloaded.contains(id));
    }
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
                log_full: false,
                shared_guard: false,
                not_loaded: false,
                label,
            }
        })
        .collect()
}
