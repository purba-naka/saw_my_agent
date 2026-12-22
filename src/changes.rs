//! Which files a session changed, from the snapshots that bracket it.
//!
//! Read-only: this module never creates snapshots or touches the working
//! tree. A guard's changes cover the whole working tree during the guarded
//! command (edits by the user included); a race attempt's cover its own
//! worktree.

use std::collections::HashMap;

use serde::Serialize;

use crate::activity::{Session, Source};
use crate::diff::{self, Change};
use crate::error::{Error, Result, sanitize_diagnostic};
use crate::snapshot::{Snapshot, short};
use crate::store::Repo;

/// Note on a guard whose command is still running; its changes will appear.
pub const STILL_RUNNING: &str = "Guard still running: changes appear when it finishes.";
/// Blobs above this size are not diffed inline.
const MAX_BLOB_BYTES: u64 = 512 * 1024;
/// Patch text kept per file after sanitizing.
const MAX_PATCH_BYTES: usize = 256 * 1024;

/// File changes for one guard or race attempt. `changes` is `None` when they
/// are not known; `note` says why.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChangeSet {
    /// `guard <id>`, `race <run>/<n>`, or `none`.
    pub origin: String,
    /// Tree before and after; both present when `changes` is known.
    pub from: Option<String>,
    pub to: Option<String>,
    /// Guard's before snapshot, the recovery point for `restore`.
    pub before: Option<String>,
    pub changes: Option<Vec<Change>>,
    pub note: Option<String>,
}

impl ChangeSet {
    fn unknown(origin: &str, before: Option<String>, note: String) -> ChangeSet {
        ChangeSet {
            origin: origin.to_owned(),
            from: None,
            to: None,
            before,
            changes: None,
            note: Some(note),
        }
    }
}

/// Guards a hook session ran under, in order of first appearance. A resumed
/// Claude session can span several guards.
pub fn guard_ids(session: &Session) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let marks = session.lifecycle.iter().map(|m| (m.ts_ms, &m.guard_id));
    let calls = session.entries.iter().map(|e| (e.ts_ms, &e.guard_id));
    let mut all: Vec<_> = marks.chain(calls).collect();
    all.sort_by_key(|(ts, _)| *ts);
    for (_, id) in all {
        if let Some(id) = id
            && !ids.contains(id)
        {
            ids.push(id.clone());
        }
    }
    ids
}

/// Change sets for a session. Never fails: each problem becomes a note.
/// `snapshots` is `snapshot::list(repo)`, passed in so callers list once.
pub fn for_session(repo: &Repo, session: &Session, snapshots: &[Snapshot]) -> Vec<ChangeSet> {
    for_session_cached(repo, session, snapshots, &mut HashMap::new())
}

/// Like `for_session`, reusing sets already computed in `cache` (keyed by
/// origin) so a guard shared by several sessions is diffed once per
/// invocation. Only for one-shot callers: entries never expire.
pub fn for_session_cached(
    repo: &Repo,
    session: &Session,
    snapshots: &[Snapshot],
    cache: &mut HashMap<String, ChangeSet>,
) -> Vec<ChangeSet> {
    match session.source {
        Source::Race => {
            let target = session.label.strip_prefix("race ").unwrap_or_default();
            vec![cached(cache, format!("race {target}"), || {
                for_race(repo, target)
            })]
        }
        Source::Guard => {
            let id = session.label.strip_prefix("guard ").unwrap_or_default();
            vec![cached(cache, format!("guard {id}"), || {
                for_guard(repo, id, snapshots)
            })]
        }
        Source::Hook => {
            let ids = guard_ids(session);
            if ids.is_empty() {
                return vec![ChangeSet::unknown(
                    "none",
                    None,
                    "Not recorded: this session did not run under `saw-my-agent guard`.".into(),
                )];
            }
            ids.iter()
                .map(|id| {
                    cached(cache, format!("guard {id}"), || {
                        for_guard(repo, id, snapshots)
                    })
                })
                .collect()
        }
    }
}

fn cached(
    cache: &mut HashMap<String, ChangeSet>,
    origin: String,
    compute: impl FnOnce() -> ChangeSet,
) -> ChangeSet {
    cache.entry(origin).or_insert_with(compute).clone()
}

/// Finds a snapshot in the caller's list, then in a fresh listing taken at
/// most once: the caller's list may predate a guard that started or
/// finished since.
fn find_snapshot(
    repo: &Repo,
    listed: &[Snapshot],
    fresh: &mut Option<Vec<Snapshot>>,
    id: &str,
) -> Option<Snapshot> {
    if let Some(s) = listed.iter().find(|s| s.id == id) {
        return Some(s.clone());
    }
    let fresh = fresh.get_or_insert_with(|| crate::snapshot::list(repo).unwrap_or_default());
    fresh.iter().find(|s| s.id == id).cloned()
}

fn for_guard(repo: &Repo, id: &str, snapshots: &[Snapshot]) -> ChangeSet {
    let origin = format!("guard {id}");
    let Some((record, running)) = crate::guard::guard_status(repo, id) else {
        return ChangeSet::unknown(&origin, None, "Guard record missing or unreadable.".into());
    };
    let mut fresh = None;
    let Some(before) = find_snapshot(repo, snapshots, &mut fresh, &record.before) else {
        return ChangeSet::unknown(&origin, None, "Before snapshot not found.".into());
    };
    // The manifest is only a pointer: the snapshots themselves must say they
    // are this guard's before/after pair, as `guard::last_session` requires.
    if !crate::guard::is_guard_before(&before) {
        return ChangeSet::unknown(
            &origin,
            None,
            "Guard record does not point at a guard before snapshot; not trusted.".into(),
        );
    }
    let recovery = Some(before.id.clone());
    let Some(after_id) = &record.after else {
        if running {
            return ChangeSet::unknown(&origin, recovery, STILL_RUNNING.into());
        }
        return ChangeSet::unknown(
            &origin,
            recovery,
            format!(
                "Guard did not finish. Compare with: saw-my-agent diff {}",
                short(&before.id)
            ),
        );
    };
    let Some(after) = find_snapshot(repo, snapshots, &mut fresh, after_id) else {
        return ChangeSet::unknown(&origin, recovery, "After snapshot not found.".into());
    };
    if !crate::guard::is_guard_pair(&before, &after) {
        return ChangeSet::unknown(
            &origin,
            recovery,
            "Guard record does not match its snapshots (the after snapshot does not name this \
             before snapshot); not trusted."
                .into(),
        );
    }
    known(repo, origin, &before.tree, &after.tree, recovery)
}

fn for_race(repo: &Repo, target: &str) -> ChangeSet {
    let origin = format!("race {target}");
    // Canonical numbers only: `01` would name the same attempt as `1`.
    let parsed = target.split_once('/').and_then(|(id, raw)| {
        let n = raw.parse::<usize>().ok()?;
        (n.to_string() == raw).then_some((id, n))
    });
    let Some((id, n)) = parsed else {
        return ChangeSet::unknown(&origin, None, "Invalid race attempt label.".into());
    };
    match crate::race::attempt_trees(repo, id, n) {
        Ok((from, to)) => known(repo, origin, &from, &to, None),
        Err(e) => ChangeSet::unknown(&origin, None, sanitize_diagnostic(&e.to_string(), 400)),
    }
}

fn known(repo: &Repo, origin: String, from: &str, to: &str, before: Option<String>) -> ChangeSet {
    match diff::diff_trees(repo.git(), from, to) {
        Ok(changes) => ChangeSet {
            origin,
            from: Some(from.to_owned()),
            to: Some(to.to_owned()),
            before,
            changes: Some(changes),
            note: None,
        },
        Err(e) => ChangeSet::unknown(&origin, before, sanitize_diagnostic(&e.to_string(), 400)),
    }
}

/// All-zero object ID: the side of an added or deleted file that has no blob.
fn is_zero(oid: &str) -> bool {
    oid.bytes().all(|b| b == b'0')
}

/// Path for a patch header line: every control character (newline and tab
/// included) is escaped so a name can never start a fake patch line.
fn header_path(path: &str) -> String {
    path.chars()
        .map(|c| {
            if c.is_control() {
                c.escape_unicode().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// Git's binary test: a NUL byte in the first 8000 bytes.
fn looks_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8000)].contains(&0)
}

/// Sanitized patch for one changed file. Large blobs and submodules are
/// described instead of diffed.
///
/// The two blob IDs are diffed directly, never a path: a pathspec would also
/// match a directory with the same name (file -> directory changes) and so
/// pull a whole subtree past the size cap. Git cannot diff against the
/// all-zero side of an added or deleted file, so that patch is built here
/// from the one blob.
pub fn file_patch(repo: &Repo, set: &ChangeSet, change: &Change) -> Result<String> {
    let (Some(from), Some(to)) = (&set.from, &set.to) else {
        return Err(Error::Operational(
            "changes are not known for this session".into(),
        ));
    };
    if change.old_mode == "160000" || change.new_mode == "160000" {
        return Ok("Submodule change: open the submodule to inspect it.".into());
    }
    let (old, new) = (change.old_oid.as_str(), change.new_oid.as_str());
    for oid in [old, new] {
        if is_zero(oid) {
            continue;
        }
        let size = repo.git().object_size(oid)?;
        if size > MAX_BLOB_BYTES {
            return Ok(format!(
                "File too large for an inline diff ({} KiB). Use: git diff {} {} -- <path>",
                size / 1024,
                short(from),
                short(to)
            ));
        }
    }
    let path = header_path(&change.path);
    let old_name = if is_zero(old) {
        "/dev/null".to_owned()
    } else {
        format!("a/{path}")
    };
    let new_name = if is_zero(new) {
        "/dev/null".to_owned()
    } else {
        format!("b/{path}")
    };
    let mut out = format!("diff --git a/{path} b/{path}\n");
    if is_zero(old) {
        out.push_str(&format!("new file mode {}\n", change.new_mode));
    } else if is_zero(new) {
        out.push_str(&format!("deleted file mode {}\n", change.old_mode));
    } else if change.old_mode != change.new_mode {
        out.push_str(&format!(
            "old mode {}\nnew mode {}\n",
            change.old_mode, change.new_mode
        ));
    }
    let binary = format!("Binary files {old_name} and {new_name} differ\n");
    let hunks = if is_zero(old) || is_zero(new) {
        let added = is_zero(old);
        let bytes = repo.git().blob_bytes(if added { new } else { old })?;
        if looks_binary(&bytes) {
            out.push_str(&binary);
            None
        } else {
            one_sided_hunk(&String::from_utf8_lossy(&bytes), added)
        }
    } else if old == new {
        // Mode-only change: the header above is the whole patch.
        None
    } else {
        let raw = repo.git().diff_blobs(old, new)?;
        let raw = String::from_utf8_lossy(&raw);
        // Git names blobs by ID in its own header; keep only from the
        // first hunk (or binary notice) on, under the path header above.
        let start = raw
            .split_inclusive('\n')
            .scan(0, |offset, line| {
                let at = *offset;
                *offset += line.len();
                Some((at, line))
            })
            .find(|(_, line)| line.starts_with("@@") || line.starts_with("Binary files "));
        match start {
            Some((_, line)) if line.starts_with("Binary files ") => {
                out.push_str(&binary);
                None
            }
            Some((at, _)) => Some(raw[at..].to_owned()),
            None => {
                return Err(Error::Operational(
                    "Git returned no patch for a reported change".into(),
                ));
            }
        }
    };
    if let Some(hunks) = hunks {
        out.push_str(&format!("--- {old_name}\n+++ {new_name}\n"));
        out.push_str(&hunks);
    }
    Ok(clean_patch(&out))
}

/// The single hunk of an added (`+`) or deleted (`-`) file; `None` for an
/// empty file, which Git also shows as a header only.
fn one_sided_hunk(text: &str, added: bool) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let (body, no_eol) = match text.strip_suffix('\n') {
        Some(body) => (body, false),
        None => (text, true),
    };
    let lines: Vec<&str> = body.split('\n').collect();
    let range = match lines.len() {
        1 => "1".to_owned(),
        n => format!("1,{n}"),
    };
    let (mut out, sign) = if added {
        (format!("@@ -0,0 +{range} @@\n"), '+')
    } else {
        (format!("@@ -{range} +0,0 @@\n"), '-')
    };
    for line in lines {
        out.push(sign);
        out.push_str(line);
        out.push('\n');
    }
    if no_eol {
        out.push_str("\\ No newline at end of file\n");
    }
    Some(out)
}

/// Drops the CR of CRLF line ends (otherwise shown escaped on every line),
/// then escapes the remaining control characters and caps the size.
fn clean_patch(text: &str) -> String {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    sanitize_diagnostic(&lines.join("\n"), MAX_PATCH_BYTES)
}

/// One patch line coloured like `git diff --color` would, for terminals.
pub fn patch_line_color(line: &str) -> Option<&'static str> {
    use crate::style;
    if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff --git") {
        Some(style::BOLD)
    } else if line.starts_with('+') {
        Some(style::GREEN)
    } else if line.starts_with('-') {
        Some(style::RED)
    } else if line.starts_with("@@") {
        Some(style::CYAN)
    } else {
        None
    }
}

/// Plain or coloured outline of change sets for `activity --text --changes`.
/// `patches` adds each file's patch, computed one file at a time.
pub fn render_text(repo: &Repo, sets: &[ChangeSet], patches: bool, colour: bool) -> String {
    use crate::style::{self, paint};
    let mut out = String::new();
    for set in sets {
        let origin = sanitize_diagnostic(&set.origin, 200);
        let Some(changes) = &set.changes else {
            let note = set.note.as_deref().unwrap_or("Changes not known.");
            out.push_str(&format!("  Changes ({origin}): {note}\n"));
            continue;
        };
        let c = diff::counts(changes);
        out.push_str(&format!(
            "  {} ({origin}): {} file(s), {} added, {} modified, {} deleted\n",
            paint(colour, style::BOLD, "Changes"),
            changes.len(),
            c.added,
            c.modified,
            c.deleted
        ));
        if set.origin.starts_with("guard ") {
            out.push_str(&paint(
                colour,
                style::DIM,
                "    Whole working tree during the guarded command, not only the agent's edits.",
            ));
            out.push('\n');
        }
        for change in changes {
            let letter = change.letter();
            out.push_str(&format!(
                "    {}  {}\n",
                paint(colour, style::change_color(letter), &letter.to_string()),
                sanitize_diagnostic(&change.path, 4096)
            ));
            if !patches {
                continue;
            }
            let text = file_patch(repo, set, change)
                .unwrap_or_else(|e| sanitize_diagnostic(&e.to_string(), 400));
            for line in text.lines() {
                let shown = match patch_line_color(line) {
                    Some(color) => paint(colour, color, line),
                    None => line.to_owned(),
                };
                out.push_str(&format!("        {shown}\n"));
            }
        }
        if let Some(before) = set.before.as_deref().filter(|_| !changes.is_empty()) {
            out.push_str(&format!(
                "    Undo (preview first): saw-my-agent restore {}\n",
                short(before)
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::Entry;
    use crate::race::common::TempRepo;

    fn hook_session(guards: &[Option<&str>]) -> Session {
        Session {
            source: Source::Hook,
            label: "hook s".into(),
            started_ms: 1,
            ended_ms: None,
            lifecycle: Vec::new(),
            entries: guards
                .iter()
                .enumerate()
                .map(|(i, g)| Entry {
                    ts_ms: i as u64 + 1,
                    tool: "Read".into(),
                    guard_id: g.map(str::to_owned),
                    ..Entry::default()
                })
                .collect(),
            unreadable_lines: 0,
        }
    }

    fn guarded(t: &TempRepo, repo: &Repo, file: &str) -> String {
        let cmd: Vec<String> = ["git", "config", &format!("--file={file}"), "a.b", "c"]
            .map(String::from)
            .to_vec();
        crate::guard::run(repo, t.path(), &cmd).unwrap().guard_id
    }

    #[test]
    fn guard_sessions_resolve_to_their_snapshots() {
        let t = TempRepo::new();
        t.write("base.txt", "x");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let first = guarded(&t, &repo, "one.txt");
        let second = guarded(&t, &repo, "two.txt");
        let snaps = crate::snapshot::list(&repo).unwrap();

        let sets = for_session(
            &repo,
            &hook_session(&[Some(&first), None, Some(&second), Some(&first)]),
            &snaps,
        );
        assert_eq!(sets.len(), 2, "one set per guard, in order");
        let paths = |s: &ChangeSet| -> Vec<String> {
            s.changes
                .as_ref()
                .unwrap()
                .iter()
                .map(|c| c.path.clone())
                .collect()
        };
        assert_eq!(paths(&sets[0]), ["one.txt"]);
        assert_eq!(paths(&sets[1]), ["two.txt"]);
        assert!(sets[0].before.is_some() && sets[0].note.is_none());

        let none = for_session(&repo, &hook_session(&[None]), &snaps);
        assert!(
            none[0].changes.is_none() && none[0].note.as_deref().unwrap().contains("Not recorded")
        );
        let missing = for_session(&repo, &hook_session(&[Some("g1")]), &snaps);
        assert!(missing[0].note.as_deref().unwrap().contains("missing"));

        let patch = file_patch(&repo, &sets[0], &sets[0].changes.as_ref().unwrap()[0]).unwrap();
        assert!(
            patch.contains("one.txt") && patch.contains("+\tb = c"),
            "{patch}"
        );
    }

    #[test]
    fn foreign_or_unfinished_guard_records_are_not_trusted() {
        let t = TempRepo::new();
        t.write("base.txt", "x");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let id = guarded(&t, &repo, "one.txt");
        let snaps = crate::snapshot::list(&repo).unwrap();
        let manifest = repo.saw_dir().join("guards").join(&id).join("guard.json");
        let record = crate::guard::guard_record(&repo, &id).unwrap();
        let head = repo.git().head_commit().unwrap().unwrap();

        std::fs::write(
            &manifest,
            serde_json::json!({"guard_id": id, "before": head, "after": record.after}).to_string(),
        )
        .unwrap();
        let foreign = for_session(&repo, &hook_session(&[Some(&id)]), &snaps);
        assert!(
            foreign[0].changes.is_none(),
            "a non-snapshot commit is never diffed"
        );

        std::fs::write(
            &manifest,
            serde_json::json!({"guard_id": id, "before": record.before, "after": null}).to_string(),
        )
        .unwrap();
        let open = for_session(&repo, &hook_session(&[Some(&id)]), &snaps);
        assert!(open[0].note.as_deref().unwrap().contains("did not finish"));
        assert_eq!(open[0].before.as_deref(), Some(record.before.as_str()));
    }

    #[test]
    fn race_attempts_use_their_evidence_refs() {
        let t = TempRepo::new();
        t.write("base.txt", "x");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        crate::race::execute(
            &repo,
            &["mock:pass".to_string(), "mock:fail".to_string()],
            "p",
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let id = crate::race::list(&repo).unwrap()[0].id.clone();
        let session = Session {
            source: Source::Race,
            label: format!("race {id}/1"),
            ..hook_session(&[])
        };
        let sets = for_session(&repo, &session, &[]);
        let paths: Vec<_> = sets[0]
            .changes
            .as_ref()
            .unwrap()
            .iter()
            .map(|c| c.path.as_str())
            .collect();
        assert_eq!(paths, ["mock-result.txt"]);

        let head = repo.git().head_commit().unwrap().unwrap();
        repo.git()
            .run(&["update-ref", &format!("refs/saw/runs/{id}/1"), &head])
            .unwrap();
        let tampered = for_session(&repo, &session, &[]);
        assert!(tampered[0].changes.is_none());
        assert!(
            tampered[0].note.as_deref().unwrap().contains("evidence"),
            "{tampered:?}"
        );
        let missing = Session {
            label: format!("race {id}/9"),
            ..session
        };
        assert!(for_session(&repo, &missing, &[])[0].changes.is_none());
    }

    #[test]
    fn patches_use_literal_paths_and_skip_large_blobs() {
        let t = TempRepo::new();
        t.write("base.txt", "x");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let a = crate::snapshot::create(&repo, None).unwrap().snapshot;
        t.write("-a[1].txt", "literal\n");
        t.write("-a1.txt", "glob would match me\n");
        t.write("big.txt", "y".repeat(600 * 1024));
        let b = crate::snapshot::create(&repo, None).unwrap().snapshot;
        let changes = diff::diff_trees(repo.git(), &a.tree, &b.tree).unwrap();
        let set = ChangeSet {
            origin: "test".into(),
            from: Some(a.tree.clone()),
            to: Some(b.tree.clone()),
            before: None,
            changes: Some(changes.clone()),
            note: None,
        };
        let pick = |p: &str| changes.iter().find(|c| c.path == p).unwrap();
        let literal = file_patch(&repo, &set, pick("-a[1].txt")).unwrap();
        assert!(
            literal.contains("+literal") && !literal.contains("glob would match"),
            "{literal}"
        );
        let big = file_patch(&repo, &set, pick("big.txt")).unwrap();
        assert!(big.starts_with("File too large"), "{big}");
    }

    fn set_between(repo: &Repo, a: &Snapshot, b: &Snapshot) -> ChangeSet {
        known(repo, "test".into(), &a.tree, &b.tree, None)
    }

    #[test]
    fn swapped_or_foreign_manifests_are_unknown_with_a_note() {
        let t = TempRepo::new();
        t.write("base.txt", "x");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let id = guarded(&t, &repo, "one.txt");
        let record = crate::guard::guard_record(&repo, &id).unwrap();
        let manifest = repo.saw_dir().join("guards").join(&id).join("guard.json");
        let write = |before: &str, after: Option<&str>| {
            let json = serde_json::json!({"guard_id": id, "before": before, "after": after});
            std::fs::write(&manifest, json.to_string()).unwrap();
        };
        let after = record.after.clone().unwrap();
        let session = hook_session(&[Some(&id)]);

        write(&after, Some(&record.before));
        let snaps = crate::snapshot::list(&repo).unwrap();
        let swapped = &for_session(&repo, &session, &snaps)[0];
        assert!(swapped.changes.is_none() && swapped.before.is_none());
        assert!(swapped.note.as_deref().unwrap().contains("not trusted"));

        // A real before snapshot, but an after from another guard.
        t.write("base.txt", "y");
        let other = guarded(&t, &repo, "two.txt");
        let other_after = crate::guard::guard_record(&repo, &other).unwrap().after;
        write(&record.before, other_after.as_deref());
        let snaps = crate::snapshot::list(&repo).unwrap();
        let foreign = &for_session(&repo, &session, &snaps)[0];
        assert!(foreign.changes.is_none());
        assert!(foreign.note.as_deref().unwrap().contains("not trusted"));

        // An unfinished record must still point at a guard before snapshot.
        t.write("base.txt", "z");
        let manual = crate::snapshot::create(&repo, None).unwrap().snapshot;
        write(&manual.id, None);
        let snaps = crate::snapshot::list(&repo).unwrap();
        let open = &for_session(&repo, &session, &snaps)[0];
        assert!(open.before.is_none(), "no undo hint for a manual snapshot");
        assert!(open.note.as_deref().unwrap().contains("not trusted"));

        // The snapshot list may predate the guard: the record still resolves.
        write(&record.before, Some(&after));
        let ok = &for_session(&repo, &session, &[])[0];
        assert!(ok.changes.is_some(), "{ok:?}");
    }

    #[test]
    fn file_to_directory_patch_excludes_the_subtree() {
        let t = TempRepo::new();
        t.write("base.txt", "x");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        t.write("foo", "file\n");
        let a = crate::snapshot::create(&repo, None).unwrap().snapshot;
        std::fs::remove_file(t.file("foo")).unwrap();
        t.write("foo/inner.txt", "SUBTREE\n");
        let b = crate::snapshot::create(&repo, None).unwrap().snapshot;
        let set = set_between(&repo, &a, &b);
        let changes = set.changes.clone().unwrap();
        let foo = changes.iter().find(|c| c.path == "foo").unwrap();
        let patch = file_patch(&repo, &set, foo).unwrap();
        assert!(
            patch.contains("deleted file mode") && patch.contains("-file"),
            "{patch}"
        );
        assert!(
            !patch.contains("SUBTREE") && !patch.contains("inner"),
            "{patch}"
        );
        let inner = changes.iter().find(|c| c.path == "foo/inner.txt").unwrap();
        let patch = file_patch(&repo, &set, inner).unwrap();
        assert!(
            patch.starts_with("diff --git a/foo/inner.txt b/foo/inner.txt\n"),
            "{patch}"
        );
        assert!(patch.contains("+++ b/foo/inner.txt\n@@ -0,0 +1 @@\n+SUBTREE"));
    }

    #[test]
    fn crlf_and_non_utf8_content_patch_cleanly() {
        let t = TempRepo::new();
        t.write("crlf.txt", "one\r\ntwo\r\n");
        t.write("latin.txt", b"caf\xe9\n".as_slice());
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let a = crate::snapshot::create(&repo, None).unwrap().snapshot;
        t.write("crlf.txt", "one\r\nTWO\r\n");
        t.write("latin.txt", b"na\xefve\n".as_slice());
        t.write("new.bin", b"\xff\xfe raw".as_slice());
        t.write("empty.txt", "");
        let b = crate::snapshot::create(&repo, None).unwrap().snapshot;
        let set = set_between(&repo, &a, &b);
        let changes = set.changes.clone().unwrap();
        let patch = |p: &str| {
            let c = changes.iter().find(|c| c.path == p).unwrap();
            file_patch(&repo, &set, c).unwrap()
        };
        let crlf = patch("crlf.txt");
        assert!(crlf.contains("-two\n+TWO\n"), "{crlf}");
        assert!(!crlf.contains("\\u{d}"), "{crlf}");
        assert!(
            crlf.starts_with("diff --git a/crlf.txt b/crlf.txt\n"),
            "{crlf}"
        );
        assert!(
            crlf.contains("--- a/crlf.txt\n+++ b/crlf.txt\n@@"),
            "{crlf}"
        );

        let latin = patch("latin.txt");
        assert!(
            latin.contains("-caf\u{fffd}") && latin.contains("+na\u{fffd}ve"),
            "{latin}"
        );
        let raw = patch("new.bin");
        assert!(
            raw.contains("+\u{fffd}\u{fffd} raw\n\\ No newline at end of file"),
            "{raw}"
        );
        let empty = patch("empty.txt");
        assert!(
            empty.contains("new file mode") && !empty.contains("@@"),
            "{empty}"
        );
    }

    #[test]
    fn binary_blobs_are_described() {
        let t = TempRepo::new();
        t.write("bin", b"\0one".as_slice());
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let a = crate::snapshot::create(&repo, None).unwrap().snapshot;
        t.write("bin", b"\0two".as_slice());
        t.write("added.bin", b"\0new".as_slice());
        let b = crate::snapshot::create(&repo, None).unwrap().snapshot;
        let set = set_between(&repo, &a, &b);
        for change in set.changes.as_ref().unwrap() {
            let patch = file_patch(&repo, &set, change).unwrap();
            assert!(patch.contains("Binary files"), "{patch}");
            assert!(
                !patch.contains(&change.new_oid),
                "blob IDs are not paths: {patch}"
            );
        }
    }

    #[test]
    fn non_canonical_race_labels_are_rejected() {
        let t = TempRepo::new();
        t.write("base.txt", "x");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        crate::race::execute(
            &repo,
            &["mock:pass".into(), "mock:pass".into()],
            "p",
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let id = crate::race::list(&repo).unwrap()[0].id.clone();
        let race = |n: &str| Session {
            source: Source::Race,
            label: format!("race {id}/{n}"),
            ..hook_session(&[])
        };
        assert!(for_session(&repo, &race("1"), &[])[0].changes.is_some());
        for bad in ["01", "+1", " 1", "1/1"] {
            let set = &for_session(&repo, &race(bad), &[])[0];
            assert!(
                set.note.as_deref() == Some("Invalid race attempt label."),
                "{bad}: {set:?}"
            );
        }
    }

    #[test]
    fn a_shared_guard_is_computed_once_per_cache() {
        let t = TempRepo::new();
        t.write("base.txt", "x");
        t.commit_all("base");
        let repo = Repo::open(t.path()).unwrap();
        let id = guarded(&t, &repo, "one.txt");
        let snaps = crate::snapshot::list(&repo).unwrap();
        let mut cache = HashMap::new();
        let first = for_session_cached(&repo, &hook_session(&[Some(&id)]), &snaps, &mut cache);
        let guard = Session {
            source: Source::Guard,
            label: format!("guard {id}"),
            ..hook_session(&[])
        };
        let second = for_session_cached(&repo, &guard, &snaps, &mut cache);
        assert_eq!(cache.len(), 1);
        assert_eq!(first, second);
        assert!(first[0].changes.is_some());
    }
}
