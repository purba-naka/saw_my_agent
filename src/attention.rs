//! Risky supply-chain activity in one recorded session: packages an agent
//! brought in, where they come from, and other steps that can run code later.
//!
//! Local only: nothing is looked up, so known vulnerabilities are not part of
//! this. `compare_packages` reads manifests through Git and depends only on
//! the change sets; `analyse` joins them with the recorded calls.

use std::path::Path;

use serde::Serialize;

use crate::activity::{Entry, Session, Source, batched, canonical, file_calls, hidden_calls};
use crate::changes::ChangeSet;
use crate::diff::Change;
use crate::insights::{self, TouchedFile};
use crate::store::Repo;

mod commands;
mod declared;
mod findings;
mod installed;
mod managers;
mod manifests;
mod options;
mod origins;
mod packages;
mod requests;
mod shell;
mod text;
mod toml;

use commands::Step;
use manifests::{Difference, Kind};
pub use origins::Ecosystem;
use origins::Origin;
pub use text::{render_text, summary};

/// Lockfiles of large projects are a few MiB.
const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;
/// Each one takes a few Git processes.
const MAX_MANIFESTS: usize = 200;
/// Nobody reads more; a hostile file could give very many.
const MAX_FINDINGS: usize = 100;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Attention {
    /// `Check` before `Note`.
    pub findings: Vec<Finding>,
    /// What was not looked at. Never empty: no finding does not mean safe.
    pub not_checked: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// Worth looking at now.
    Check,
    Note,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    /// Not from the ecosystem's usual registry.
    PackageOrigin,
    InstallScript,
    PipedScript,
    /// A file whose commands other tools run by themselves.
    AutoRun,
    Registry,
    NewPackages,
    /// Asked for on a command line; nothing shows that it was installed.
    InstallRequest,
    RunOnce,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Finding {
    pub level: Level,
    pub kind: FindingKind,
    /// With `kind`, names this finding while its text changes as the session
    /// grows.
    #[serde(skip)]
    pub about: String,
    pub text: String,
    pub advice: &'static str,
    /// Indices into `Session::entries`.
    pub calls: Vec<usize>,
    pub paths: Vec<String>,
}

/// What the change sets of a session did to manifests and lockfiles.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Packages {
    differences: Vec<Difference>,
    /// Changed files that list packages but were not read, with the reason.
    unread: Vec<String>,
    /// Changed files inside installed packages.
    installed: usize,
}

/// Reads the old and new content of changed manifests from Git objects.
pub fn compare_packages(repo: &Repo, sets: &[ChangeSet]) -> Packages {
    let mut packages = Packages::default();
    for (index, set) in sets.iter().enumerate() {
        let mut changes = Vec::new();
        for change in set.changes.iter().flatten() {
            let Some(kind) = manifests::kind(&change.path) else {
                continue;
            };
            if manifests::is_installed(&change.path) {
                packages.installed += 1;
            } else {
                changes.push((kind, change));
            }
        }
        for &(kind, change) in &changes {
            if change.letter() == 'D' {
                let gone = kind
                    .ecosystem()
                    .map(|e| manifests::deleted(&change.path, e));
                packages
                    .differences
                    .extend(gone.map(|d| Difference { set: index, ..d }));
                continue;
            }
            let compared = if packages.differences.len() < MAX_MANIFESTS {
                difference(repo, kind, change, old_content(&changes, kind, change))
            } else {
                Err("too many package files")
            };
            match compared {
                Ok(d) => packages.differences.push(Difference { set: index, ..d }),
                Err(why) => packages.unread.push(format!("{} ({why})", change.path)),
            }
        }
    }
    packages.unread.sort();
    packages.unread.dedup();
    packages
}

/// The blob to compare with; for a file that was moved, the one it had before.
fn old_content<'a>(
    changes: &[(Kind, &'a Change)],
    kind: Kind,
    change: &'a Change,
) -> Option<&'a str> {
    if change.letter() != 'A' {
        return Some(&change.old_oid);
    }
    let with = |letter| {
        let same = changes
            .iter()
            .filter(move |(k, c)| *k == kind && c.letter() == letter);
        same.map(|(_, c)| *c)
    };
    let same = with('D').find(|gone| gone.old_oid == change.new_oid);
    // Moved and edited: only clear when there is one of each.
    let single = || {
        let gone = with('D').next()?;
        (with('D').count() == 1 && with('A').count() == 1).then_some(gone)
    };
    same.or_else(single).map(|gone| gone.old_oid.as_str())
}

fn difference(
    repo: &Repo,
    kind: Kind,
    change: &Change,
    old: Option<&str>,
) -> Result<Difference, &'static str> {
    if kind == Kind::Unread {
        return Err("format not supported");
    }
    let load = |oid: &str| {
        let size = repo.git().object_size(oid).map_err(|_| "not readable")?;
        if size > MAX_MANIFEST_BYTES {
            return Err("too large");
        }
        let bytes = repo.git().blob_bytes(oid).map_err(|_| "not readable")?;
        manifests::read(kind, &bytes).ok_or("unexpected content")
    };
    let old = old.map(load).transpose()?;
    let new = load(&change.new_oid)?;
    Ok(manifests::compare(&change.path, old.as_ref(), &new))
}

/// A step read from a recorded shell call.
struct Seen {
    call: usize,
    step: Step,
}

/// What the rules look at besides manifests.
struct Context<'a> {
    entries: &'a [Entry],
    seen: &'a [Seen],
    files: &'a [TouchedFile],
    root: &'a Path,
    race: bool,
}

/// `packages` must come from `compare_packages` with the same `sets`.
pub fn analyse(
    session: &Session,
    sets: &[ChangeSet],
    packages: &Packages,
    root: &Path,
) -> Attention {
    let entries = &session.entries;
    let mut seen = Vec::new();
    let (mut without_input, mut cut) = (0, 0);
    for (call, e) in entries.iter().enumerate() {
        let calls = batched(&e.tool, &e.input).unwrap_or_else(|| vec![(&e.tool, &e.input)]);
        for (tool, input) in calls {
            // A batch gets here only when its calls were not recorded.
            if !matches!(canonical(tool), "Bash" | "PowerShell" | "batch") {
                continue;
            }
            match input["command"].as_str() {
                Some(command) => {
                    cut += usize::from(input["_truncated"] == true);
                    let powershell = canonical(tool) == "PowerShell";
                    let steps = commands::steps(command, powershell).into_iter();
                    seen.extend(steps.map(|step| Seen { call, step }));
                }
                None => without_input += 1,
            }
        }
    }
    let files = insights::touched_files(session, sets, root);
    let context = Context {
        entries,
        seen: &seen,
        files: &files,
        root,
        race: session.source == Source::Race,
    };
    let mut found = packages::from_files(&context, &packages.differences);
    found.extend(findings::from_files(&files, entries));
    found.extend(requests::from_steps(&context, &packages.differences));
    let mut found = findings::merged(found);
    for finding in &mut found {
        findings::tell_failures(finding, entries);
    }
    // Stable, so findings of one level stay in the order above.
    found.sort_by_key(|f| f.level);
    let more = found.len().saturating_sub(MAX_FINDINGS);
    found.truncate(MAX_FINDINGS);

    let mut not_checked = vec![CVE_NOTE.to_owned()];
    if more > 0 {
        not_checked.push(format!("{more} more finding(s) are not listed."));
    }
    not_checked.extend(gaps(session, sets, packages));
    for (count, what) in [
        (
            without_input,
            "shell call(s) or batch(es) have no recorded command",
        ),
        (
            cut,
            "command(s) were cut when recorded and read only in part",
        ),
    ] {
        if count > 0 {
            not_checked.push(format!("{count} {what}."));
        }
    }
    Attention {
        findings: found,
        not_checked,
    }
}

const CVE_NOTE: &str =
    "Known vulnerabilities (CVE) are not looked up; no finding does not mean safe.";

/// Parts of the session that could not be looked at.
fn gaps(session: &Session, sets: &[ChangeSet], packages: &Packages) -> Vec<String> {
    let mut gaps = Vec::new();
    let unknown = sets.iter().filter(|s| s.changes.is_none()).count();
    if unknown == sets.len() {
        gaps.push(
            "Package files were not compared: that needs a finished guard or race. \
             Only commands and file calls were read."
                .into(),
        );
    } else if unknown > 0 {
        gaps.push(format!(
            "Package files were not compared for {unknown} of {} change set(s).",
            sets.len()
        ));
    }
    let changed = packages.differences.iter();
    let changed = changed.flat_map(|d| d.added.iter().chain(&d.updated));
    let unknown = changed.filter(|p| p.origin == Origin::Unknown).count();
    if unknown > 0 {
        gaps.push(format!("{unknown} package(s) have no recorded origin."));
    }
    if !packages.unread.is_empty() {
        let files = findings::listed(&packages.unread);
        gaps.push(format!("Changed but not read: {files}."));
    }
    if packages.installed > 0 {
        gaps.push(format!(
            "{} package file(s) inside node_modules or a virtual environment were not read.",
            packages.installed
        ));
    }
    if session.not_loaded {
        gaps.push("The log is over the read limit; its calls were not examined.".into());
    } else if session.unreadable_lines > 0 {
        gaps.push(format!(
            "{} log line(s) could not be read.",
            session.unreadable_lines
        ));
    }
    if session.log_full {
        gaps.push("The log reached its size limit; later calls are missing.".into());
    }
    if session.shared_guard {
        gaps.push(
            "Another session ran under the same guard; file changes may be from that one.".into(),
        );
    }
    if session.source == Source::Race {
        gaps.push("The node_modules folder of a race attempt is not looked at.".into());
    }
    let entries = &session.entries;
    let hidden: usize = entries
        .iter()
        .map(|e| hidden_calls(&e.tool, &e.input))
        .sum();
    if hidden > 0 {
        gaps.push(format!(
            "{hidden} subagent or script call(s) do not report what they ran."
        ));
    }
    let edits = entries.iter().flat_map(|e| file_calls(&e.tool, &e.input));
    let edits =
        edits.filter(|(tool, path)| path.is_none() && !matches!(canonical(tool), "Read" | "batch"));
    let edits = edits.count();
    if edits > 0 {
        gaps.push(format!("{edits} file edit(s) have no recorded path."));
    }
    gaps
}

#[cfg(test)]
mod tests;
