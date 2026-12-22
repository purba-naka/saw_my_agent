//! Which files the calls and the change sets name, in one comparable form.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use super::FileStat;
use crate::activity::{Session, Source, canonical, file_calls};
use crate::changes::ChangeSet;

/// Where a path is, seen from the session that named it.
#[derive(Default, Clone, Copy, PartialEq)]
pub(super) enum Place {
    /// In the checkout, or in a race attempt's own worktree.
    #[default]
    Inside,
    /// Absolute and elsewhere, or escaping with `..`.
    Outside,
    /// Race attempts only: in the user's checkout, not in the worktree.
    RealCheckout,
}

/// One path, with the calls that named it.
#[derive(Default)]
pub(super) struct FileUse {
    pub path: String,
    pub place: Place,
    pub read_calls: Vec<usize>,
    pub edit_calls: Vec<usize>,
    pub changed: Option<char>,
}

impl FileUse {
    /// All calls on this path, in call order.
    pub fn calls(&self) -> Vec<usize> {
        let mut calls = [self.read_calls.as_slice(), &self.edit_calls].concat();
        calls.sort_unstable();
        // One batch may name a file more than once.
        calls.dedup();
        calls
    }
}

pub(super) struct FileIndex {
    /// Keyed by the path as the file system compares it.
    files: BTreeMap<String, FileUse>,
    /// File-tool calls whose path was not recorded.
    pub without_path: usize,
    /// Hook calls with no recorded checkout whose path is not under this one:
    /// with linked worktrees they may simply belong to another of them.
    pub unplaced: bool,
}

impl FileIndex {
    /// In path order.
    pub fn files(&self) -> impl Iterator<Item = &FileUse> {
        self.files.values()
    }

    fn entry(&mut self, path: String, place: Place) -> &mut FileUse {
        self.files
            .entry(fold_case(&path))
            .or_insert_with(|| FileUse {
                path,
                place,
                ..FileUse::default()
            })
    }

    /// Most calls first, then by path.
    pub fn into_stats(self) -> Vec<FileStat> {
        let mut stats: Vec<FileStat> = self
            .files
            .into_values()
            .map(|f| FileStat {
                reads: f.read_calls.len(),
                edits: f.edit_calls.len(),
                changed: f.changed,
                path: f.path,
            })
            .collect();
        // Stable, so equal counts stay in path order.
        stats.sort_by_key(|s| Reverse(s.reads + s.edits));
        stats
    }
}

/// Maki accepts `~/`; everything else is compared as recorded.
fn expand_home(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix("~/").or_else(|| raw.strip_prefix(r"~\"))?;
    Some(format!("{}/{rest}", std::env::home_dir()?.display()))
}

/// A checkout as written and with links resolved.
struct Root {
    lexical: Parts,
    real: Parts,
}

impl Root {
    fn of(raw: &str) -> Root {
        let real = resolve(raw).unwrap_or_else(|| Parts::of(raw));
        Root {
            lexical: Parts::of(raw),
            real,
        }
    }

    /// Where `raw` is, counting a symlink, junction or short name that leads
    /// into the checkout as inside it.
    fn place(&self, raw: &str, worktree: Option<&str>) -> (String, Place) {
        if let Some(real) = resolve(raw) {
            let (path, place) = real.relative_to(&self.real, worktree);
            if place != Place::Outside {
                return (path, place);
            }
        }
        Parts::of(raw).relative_to(&self.lexical, worktree)
    }
}

/// The path with links resolved, read-only. `None` when it is relative or
/// nothing of it exists here. Network paths are left alone: the log is
/// untrusted, and merely looking one up would contact that server.
fn resolve(raw: &str) -> Option<Parts> {
    let path = Path::new(raw);
    if !path.is_absolute() || Parts::of(raw).prefix == "//" {
        return None;
    }
    path.ancestors().find_map(|ancestor| {
        let mut real: PathBuf = fs::canonicalize(ancestor).ok()?;
        real.push(path.strip_prefix(ancestor).ok()?);
        Some(Parts::of(&real.to_string_lossy()))
    })
}

pub(super) fn index(session: &Session, changes: &[ChangeSet], root: &Path) -> FileIndex {
    let here = root.to_string_lossy();
    // Resolving touches the file system, so each checkout is done once.
    let mut roots: HashMap<&str, Root> = HashMap::new();
    let worktree = race_worktree(session);
    let mut index = FileIndex {
        files: BTreeMap::new(),
        without_path: 0,
        unplaced: false,
    };
    // Changes first, so the spelling git uses is the one shown.
    let sets = changes.iter().filter_map(|set| set.changes.as_ref());
    for change in sets.flatten() {
        let (path, place) = Parts::of(&change.path).relative_to(&Parts::of(&here), None);
        index.entry(path, place).changed = Some(change.letter());
    }
    for (i, e) in session.entries.iter().enumerate() {
        for (tool, path) in file_calls(&e.tool, &e.input) {
            let Some(raw) = path else {
                index.without_path += 1;
                continue;
            };
            let absolute = expand_home(raw).or_else(|| {
                let cwd = e.cwd.as_ref()?;
                Parts::of(raw)
                    .prefix
                    .is_empty()
                    .then(|| format!("{cwd}/{raw}"))
            });
            let raw = absolute.as_deref().unwrap_or(raw);
            let checkout = e.root.as_deref().unwrap_or(&here);
            let (path, place) = roots
                .entry(checkout)
                .or_insert_with(|| Root::of(checkout))
                .place(raw, worktree.as_deref());
            index.unplaced |=
                place == Place::Outside && e.root.is_none() && session.source == Source::Hook;
            let file = index.entry(path, place);
            if canonical(tool) == "Read" {
                file.read_calls.push(i);
            } else {
                file.edit_calls.push(i);
            }
        }
    }
    index
}

/// The directory name of a race attempt's temporary worktree (see
/// `workspace`), so its paths can be matched with the attempt's changes.
fn race_worktree(session: &Session) -> Option<String> {
    if session.source != Source::Race {
        return None;
    }
    let (run, attempt) = session.label.strip_prefix("race ")?.split_once('/')?;
    Some(format!("saw-{run}-{attempt}"))
}

/// Windows file names ignore case.
fn fold_case(text: &str) -> String {
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text.to_owned()
    }
}

/// A path split lexically: the file system is never consulted.
struct Parts {
    /// `/`, `//` (network share), `C:/`, or empty for a relative path.
    prefix: String,
    names: Vec<String>,
}

impl Parts {
    fn of(raw: &str) -> Parts {
        let mut text = raw.replace('\\', "/");
        // Windows "verbatim" paths name the same files.
        if let Some(rest) = text.strip_prefix("//?/UNC/") {
            text = format!("//{rest}");
        } else if let Some(rest) = text.strip_prefix("//?/") {
            text = rest.to_owned();
        }
        let prefix = match text.as_bytes() {
            [b'/', b'/', ..] => "//".to_owned(),
            [b'/', ..] => "/".to_owned(),
            [drive, b':', b'/', ..] if drive.is_ascii_alphabetic() => {
                format!("{}:/", drive.to_ascii_uppercase() as char)
            }
            _ => String::new(),
        };
        let mut names: Vec<String> = Vec::new();
        // Every prefix has the same length in `text` as in `prefix`.
        for name in text[prefix.len()..].split('/') {
            match name {
                "" | "." => {}
                ".." if names.last().is_some_and(|last| last != "..") => {
                    names.pop();
                }
                // Above the start of a relative path `..` must be kept.
                ".." if prefix.is_empty() => names.push("..".into()),
                ".." => {}
                _ => names.push(name.to_owned()),
            }
        }
        Parts { prefix, names }
    }

    /// The path as shown (relative when inside, with `/`) and where it is.
    /// `worktree` names a race attempt's own directory.
    fn relative_to(&self, root: &Parts, worktree: Option<&str>) -> (String, Place) {
        let join = |names: &[String]| {
            if names.is_empty() {
                ".".to_owned()
            } else {
                names.join("/")
            }
        };
        if self.prefix.is_empty() {
            let escapes = self.names.first().is_some_and(|name| name == "..");
            let place = if escapes {
                Place::Outside
            } else {
                Place::Inside
            };
            return (join(&self.names), place);
        }
        if let Some(dir) = worktree
            && let Some(at) = self.names.iter().position(|name| name == dir)
        {
            return (join(&self.names[at + 1..]), Place::Inside);
        }
        let inside = !root.prefix.is_empty()
            && self.prefix == root.prefix
            && self.names.len() >= root.names.len()
            && root
                .names
                .iter()
                .zip(&self.names)
                .all(|(a, b)| fold_case(a) == fold_case(b));
        let full = || format!("{}{}", self.prefix, self.names.join("/"));
        match (inside, worktree) {
            (true, None) => (join(&self.names[root.names.len()..]), Place::Inside),
            (true, Some(_)) => (full(), Place::RealCheckout),
            (false, _) => (full(), Place::Outside),
        }
    }
}
