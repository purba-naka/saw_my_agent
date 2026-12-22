//! The rules: which steps and changes are worth a user's attention, and what
//! to say about them. Texts state what was seen, not what it means.

use std::collections::{BTreeSet, HashMap};

use super::origins::{leaves_project, masked, masked_address};
use super::{Finding, FindingKind, Level, Origin, manifests};
use crate::activity::Entry;
use crate::insights::{TouchedFile, one_line};

/// Names written out in one finding.
const LISTED: usize = 6;

/// `a, b, c and 4 more`, safe to show.
pub(super) fn listed(names: &[String]) -> String {
    let shown: Vec<String> = names.iter().take(LISTED).map(|n| shown(n)).collect();
    let shown = shown.join(", ");
    match names.len().saturating_sub(LISTED) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

/// Untrusted text on one line, without secrets in URLs.
pub(super) fn shown(text: &str) -> String {
    one_line(&masked(text))
}

/// Where a package comes from, when that is not the usual registry.
pub(super) fn unusual(origin: &Origin) -> Option<String> {
    let (what, address) = match origin {
        Origin::Git(url) => ("a Git repository", url),
        Origin::Url(url) => ("a direct download", url),
        Origin::OtherRegistry(url) => ("another registry", url),
        Origin::Path(path) if leaves_project(path) => ("a folder outside the project", path),
        Origin::Registry | Origin::Path(_) | Origin::Unknown => return None,
    };
    Some(format!("{what}: {}", one_line(&masked_address(address))))
}

pub(super) const CHECK_ORIGIN: &str =
    "Open the address and check who publishes it before you run the project.";
pub(super) const CHECK_SCRIPT: &str = "Such a script has already run if the package was installed. If you do not know the package, \
     remove it and replace the credentials this machine can reach.";
pub(super) const CHECK_NEW: &str =
    "Check that you know these names: agents can invent package names that others then register.";

pub(super) fn unique(items: impl Iterator<Item = String>) -> Vec<String> {
    items.collect::<BTreeSet<_>>().into_iter().collect()
}

pub(super) fn registry_finding(url: &str, calls: Vec<usize>, paths: Vec<String>) -> Finding {
    let url = one_line(&masked_address(url));
    Finding {
        level: Level::Check,
        kind: FindingKind::Registry,
        about: url.clone(),
        text: format!("Packages are taken from another registry: {url}"),
        advice: "Check that this registry is yours or one you trust.",
        calls,
        paths,
    }
}

/// Files whose commands run without anyone starting them: when a folder is
/// opened, an agent starts, a commit is made or CI runs.
fn runs_by_itself(path: &str) -> bool {
    let path = path.replace('\\', "/");
    let below = |folder: &str| {
        let start = path.strip_prefix(&format!("{folder}/"));
        start.or_else(|| {
            path.split_once(&format!("/{folder}/"))
                .map(|(_, rest)| rest)
        })
    };
    let one_of = |folder: &str, files: &[&str]| below(folder).is_some_and(|f| files.contains(&f));
    // GitHub only runs the ones at the top of the repository.
    path.starts_with(".github/workflows/")
        || below(".husky").is_some()
        || below(".git/hooks").is_some()
        || below(".claude/hooks").is_some()
        || below(".maki/lua").is_some()
        || one_of(".claude", &["settings.json", "settings.local.json"])
        || one_of(".maki", &["init.lua", "mcp.toml", "plugin.toml"])
        || one_of(".vscode", &["tasks.json"])
        || one_of(".cursor", &["mcp.json", "hooks.json"])
        || path == ".mcp.json"
        || path.ends_with("/.mcp.json")
}

fn sets_registry(path: &str) -> bool {
    let path = path.replace('\\', "/");
    let name = path.rsplit('/').next().unwrap_or(&path);
    matches!(
        name,
        ".npmrc" | ".yarnrc.yml" | ".yarnrc" | "pip.conf" | "pip.ini" | "bunfig.toml"
    ) || path.ends_with(".cargo/config.toml")
}

/// `entries` are the session's: an edit that was refused changed nothing.
pub(super) fn from_files(files: &[TouchedFile], entries: &[Entry]) -> Vec<Finding> {
    // Packages come with editor settings and workflows of their own.
    let files = files.iter().filter(|f| !manifests::is_installed(&f.path));
    let worked = |call: &usize| entries.get(*call).is_some_and(|e| e.ok == Some(true));
    let done = |f: &&TouchedFile| f.changed || f.edit_calls.iter().any(worked);
    let finding = |files: &[&TouchedFile], level, kind, text: &str, advice| {
        let paths: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
        (!files.is_empty()).then(|| Finding {
            level,
            kind,
            about: text.to_owned(),
            text: format!("{text}: {}", listed(&paths)),
            advice,
            calls: in_order(files.iter().flat_map(|f| f.edit_calls.clone()).collect()),
            paths,
        })
    };
    let (auto, tried): (Vec<_>, Vec<_>) = files
        .clone()
        .filter(|f| runs_by_itself(&f.path))
        .partition(done);
    let (registry, tried_registry): (Vec<_>, Vec<_>) =
        files.filter(|f| sets_registry(&f.path)).partition(done);
    let found = [
        finding(
            &auto,
            Level::Check,
            FindingKind::AutoRun,
            "Can run commands without being started",
            "Read what was changed before you open the project, start an agent in it or push.",
        ),
        finding(
            &registry,
            Level::Check,
            FindingKind::Registry,
            "Decides where packages come from",
            "Check the registry address in it.",
        ),
        finding(
            &tried,
            Level::Note,
            FindingKind::AutoRun,
            "Tried to change a file that can run commands without being started",
            "Nothing shows that the change was made.",
        ),
        finding(
            &tried_registry,
            Level::Note,
            FindingKind::Registry,
            "Tried to change a file that decides where packages come from",
            "Nothing shows that the change was made.",
        ),
    ];
    found.into_iter().flatten().collect()
}

/// Calls in order, each once.
pub(super) fn in_order(mut calls: Vec<usize>) -> Vec<usize> {
    calls.sort_unstable();
    calls.dedup();
    calls
}

/// An install that failed may still have run something, so it is not hidden.
/// What a file shows happened whatever the command reported.
pub(super) fn tell_failures(finding: &mut Finding, entries: &[Entry]) {
    if !finding.paths.is_empty() {
        return;
    }
    let failed = |&i: &usize| entries.get(i).is_some_and(|e| e.ok == Some(false));
    let count = finding.calls.iter().filter(|i| failed(i)).count();
    if count > 0 && count == finding.calls.len() {
        finding.text.push_str(" (the command ended with an error)");
    }
}

/// The same statement from several places becomes one.
pub(super) fn merged(findings: Vec<Finding>) -> Vec<Finding> {
    let mut found: Vec<Finding> = Vec::new();
    let mut known = HashMap::new();
    for f in findings {
        match known.get(&(f.level, f.kind, f.text.clone())) {
            Some(&at) => {
                let same: &mut Finding = &mut found[at];
                same.calls.extend(f.calls);
                same.paths.extend(f.paths);
            }
            None => {
                known.insert((f.level, f.kind, f.text.clone()), found.len());
                found.push(f);
            }
        }
    }
    for f in &mut found {
        f.calls = in_order(std::mem::take(&mut f.calls));
        f.paths = unique(std::mem::take(&mut f.paths).into_iter());
    }
    found
}
