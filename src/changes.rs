//! Which files a session changed, from the snapshots that bracket it.
//!
//! Read-only: this module never creates snapshots or touches the working
//! tree. A guard's changes cover the whole working tree during the guarded
//! command (edits by the user included); a race attempt's cover its own
//! worktree.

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
    match session.source {
        Source::Race => {
            let target = session.label.strip_prefix("race ").unwrap_or_default();
            vec![for_race(repo, target)]
        }
        Source::Guard => {
            let id = session.label.strip_prefix("guard ").unwrap_or_default();
            vec![for_guard(repo, id, snapshots)]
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
                .map(|id| for_guard(repo, id, snapshots))
                .collect()
        }
    }
}

fn for_guard(repo: &Repo, id: &str, snapshots: &[Snapshot]) -> ChangeSet {
    let origin = format!("guard {id}");
    let Some(record) = crate::guard::guard_record(repo, id) else {
        return ChangeSet::unknown(&origin, None, "Guard record missing or unreadable.".into());
    };
    let find = |sid: &str| snapshots.iter().find(|s| s.id == sid);
    let Some(before) = find(&record.before) else {
        return ChangeSet::unknown(&origin, None, "Before snapshot not found.".into());
    };
    let recovery = Some(before.id.clone());
    let Some(after_id) = &record.after else {
        if crate::guard::is_running(repo, id) {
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
    let Some(after) = find(after_id) else {
        return ChangeSet::unknown(&origin, recovery, "After snapshot not found.".into());
    };
    known(repo, origin, &before.tree, &after.tree, recovery)
}

fn for_race(repo: &Repo, target: &str) -> ChangeSet {
    let origin = format!("race {target}");
    let parsed = target
        .split_once('/')
        .and_then(|(id, n)| Some((id, n.parse::<usize>().ok()?)));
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

/// Sanitized patch for one changed file. Large blobs and submodules are
/// described instead of diffed.
pub fn file_patch(repo: &Repo, set: &ChangeSet, change: &Change) -> Result<String> {
    let (Some(from), Some(to)) = (&set.from, &set.to) else {
        return Err(Error::Operational(
            "changes are not known for this session".into(),
        ));
    };
    if change.old_mode == "160000" || change.new_mode == "160000" {
        return Ok("Submodule change: open the submodule to inspect it.".into());
    }
    for oid in [&change.old_oid, &change.new_oid] {
        if oid.bytes().all(|b| b == b'0') {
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
    let raw = repo.git().diff_patch_path(from, to, &change.path)?;
    Ok(sanitize_diagnostic(&raw, MAX_PATCH_BYTES))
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
}
