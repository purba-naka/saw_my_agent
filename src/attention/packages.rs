//! Findings that rest on manifests and lockfiles before and after.

use std::collections::BTreeMap;

use super::commands::{Requested, Step};
use super::findings::{
    CHECK_NEW, CHECK_ORIGIN, CHECK_SCRIPT, in_order, listed, registry_finding, shown, unique,
    unusual,
};
use super::manifests::{self, Difference, Package, key};
use super::origins::leaves_project;
use super::{Context, Ecosystem, Finding, FindingKind, Level, Origin};

/// A package that is new or different in one file.
struct Fresh<'a> {
    file: &'a Difference,
    /// Every file that shows it.
    paths: Vec<&'a str>,
    package: &'a Package,
    added: bool,
}

fn full_name(p: &Package) -> String {
    // A manifest gives the whole requirement, which may repeat the name or be
    // an address.
    let version = p.version.as_deref().filter(|v| !v.contains('/'));
    let version = version.map(|v| v.strip_prefix(p.name.as_str()).unwrap_or(v).trim());
    match version {
        Some(version) if !version.is_empty() => format!("{} {version}", p.name),
        _ => p.name.clone(),
    }
}

/// Whether a requested package is this one. A command may name only the
/// address, a lockfile the name.
pub(super) fn same_package(ecosystem: Ecosystem, asked: &Requested, known: &Package) -> bool {
    key(ecosystem, &asked.name) == key(ecosystem, &known.name)
        || same_address(&asked.origin, &known.origin)
}

/// Whether two ways of writing a Git or download address mean the same place.
fn same_address(a: &Origin, b: &Origin) -> bool {
    let place = |origin: &Origin| match origin {
        Origin::Git(url) | Origin::Url(url) => {
            let url = url.split(['#', '?']).next().unwrap_or(url);
            let url = url.trim_start_matches("git+");
            let url = url.split_once("://").map_or(url, |(_, rest)| rest);
            // The user before the host, and pip's `@branch` behind the path.
            let (host, path) = url.split_once('/').unwrap_or((url, ""));
            let host = host.rsplit('@').next().unwrap_or(host);
            let branch = |(at, _): &(usize, &str)| *at > 0 && !path[..*at].ends_with('/');
            let path = path
                .match_indices('@')
                .find(branch)
                .map_or(path, |(at, _)| &path[..at]);
            let url = format!("{host}/{path}");
            let url = url.trim_end_matches('/').trim_end_matches(".git");
            let hosts = [
                ("github:", "github.com/"),
                ("gitlab:", "gitlab.com/"),
                ("bitbucket:", "bitbucket.org/"),
                ("github.com:", "github.com/"),
                ("gitlab.com:", "gitlab.com/"),
                ("bitbucket.org:", "bitbucket.org/"),
            ];
            let short = hosts
                .iter()
                .find_map(|(from, to)| Some(format!("{to}{}", url.strip_prefix(from)?)));
            Some(short.unwrap_or_else(|| url.to_owned()))
        }
        _ => None,
    };
    place(a).is_some_and(|a| Some(a) == place(b))
}

fn folder(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

/// Whether the file at `path` is in the folder of `other` or below it.
fn beside_or_below(path: &str, other: &str) -> bool {
    let (path, other) = (folder(path), folder(other));
    let below = path.strip_prefix(other);
    other.is_empty() || below.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The lockfile of the same change set that a manifest belongs to.
fn lock_of<'a>(differences: &'a [Difference], file: &Difference) -> Option<&'a Difference> {
    let locks = differences
        .iter()
        .filter(|d| d.lock && (d.set, d.ecosystem) == (file.set, file.ecosystem));
    locks
        .filter(|d| beside_or_below(&file.path, &d.path))
        .max_by_key(|d| folder(&d.path).len())
}

/// Every new or different package once. A manifest repeats with less detail
/// what its lockfile says, so it only counts for what is not there.
fn fresh(differences: &[Difference]) -> Vec<Fresh<'_>> {
    let mut seen = BTreeMap::new();
    let mut found: Vec<Fresh> = Vec::new();
    for file in differences {
        let lock = lock_of(differences, file).filter(|_| !file.lock);
        let others = differences
            .iter()
            .filter(|d| (d.set, d.ecosystem) == (file.set, file.ecosystem) && d.path != file.path);
        let others: Vec<&Difference> = others.filter(|_| !file.lock).collect();
        let added = file.added.iter().map(|p| (p, true));
        for (package, added) in added.chain(file.updated.iter().map(|p| (p, false))) {
            let name = key(file.ecosystem, &package.name);
            let locked = lock.and_then(|l| l.locked.get(&name));
            let told = match unusual(&package.origin) {
                // The lockfile has to confirm an unusual origin.
                Some(_) => locked == Some(&true),
                // Known already, maybe moved from another manifest.
                None => {
                    locked.is_some() || (added && others.iter().any(|d| d.before.contains(&name)))
                }
            };
            if told {
                continue;
            }
            let same = (
                file.ecosystem,
                name,
                &package.version,
                &package.origin,
                package.install_script,
            );
            match seen.get(&same) {
                Some(&at) => {
                    let known: &mut Fresh = &mut found[at];
                    known.paths.push(&file.path);
                }
                None => {
                    seen.insert(same, found.len());
                    found.push(Fresh {
                        file,
                        paths: vec![&file.path],
                        package,
                        added,
                    });
                }
            }
        }
    }
    found
}

/// Installs into the project, for one package or for any.
fn installs(context: &Context, ecosystem: Ecosystem, package: Option<&Package>) -> Vec<usize> {
    let calls = context.seen.iter().filter(|s| match &s.step {
        Step::Install {
            ecosystem: e,
            packages,
            global: false,
        } => {
            *e == ecosystem
                && package.is_none_or(|w| packages.iter().any(|p| same_package(ecosystem, p, w)))
        }
        _ => false,
    });
    calls.map(|s| s.call).collect()
}

/// Calls that edited one of `paths`, or a manifest that a lockfile among them
/// belongs to. An edit that failed changed nothing.
fn edits(context: &Context, ecosystem: Ecosystem, paths: &[&str]) -> Vec<usize> {
    let is_lock = |path: &str| manifests::kind(path).is_some_and(|k| k.is_lock());
    let related = |edited: &str| {
        let same = manifests::kind(edited).and_then(|k| k.ecosystem()) == Some(ecosystem);
        let from =
            |path: &&str| edited == *path || (is_lock(path) && beside_or_below(edited, path));
        same && paths.iter().any(from)
    };
    let files = context.files.iter().filter(|f| !f.edit_calls.is_empty());
    let calls = files
        .filter(|f| related(&f.path))
        .flat_map(|f| &f.edit_calls);
    let worked = |call: &&usize| {
        context
            .entries
            .get(**call)
            .is_some_and(|e| e.ok != Some(false))
    };
    calls.filter(worked).copied().collect()
}

/// The calls that can have brought `f` in. A direct package that no command
/// named must come from an edit; an indirect one from any install.
fn evidence(context: &Context, f: &Fresh) -> Vec<usize> {
    let ecosystem = f.file.ecosystem;
    let mut calls = installs(context, ecosystem, Some(f.package));
    if calls.is_empty() {
        calls = edits(context, ecosystem, &f.paths);
        if !f.package.direct {
            calls.extend(installs(context, ecosystem, None));
        }
    }
    in_order(calls)
}

pub(super) fn from_files(context: &Context, differences: &[Difference]) -> Vec<Finding> {
    let packages = fresh(differences);
    let mut found = origins(context, &packages);
    found.extend(install_scripts(context, &packages));
    found.extend(project_settings(context, differences));
    found.extend(notes(context, &packages));
    found
}

fn all_paths(group: &[&Fresh]) -> Vec<String> {
    let paths = group.iter().flat_map(|f| &f.paths);
    unique(paths.map(|p| (*p).to_owned()))
}

/// One finding per address: a mirror serves many packages.
fn origins(context: &Context, packages: &[Fresh]) -> Vec<Finding> {
    let mut by_origin: BTreeMap<(Ecosystem, String), Vec<&Fresh>> = BTreeMap::new();
    for f in packages {
        if let Some(origin) = unusual(&f.package.origin) {
            let group = (f.file.ecosystem, origin);
            by_origin.entry(group).or_default().push(f);
        }
    }
    let finding = |((ecosystem, origin), group): ((Ecosystem, String), Vec<&Fresh>)| {
        let names = unique(group.iter().map(|f| full_name(f.package)));
        let comes = if names.len() == 1 { "comes" } else { "come" };
        let eco = ecosystem.name();
        Finding {
            level: Level::Check,
            kind: FindingKind::PackageOrigin,
            about: format!("{eco} {origin}"),
            text: format!("{} ({eco}) {comes} from {origin}", listed(&names)),
            advice: CHECK_ORIGIN,
            calls: in_order(group.iter().flat_map(|f| evidence(context, f)).collect()),
            paths: all_paths(&group),
        }
    };
    by_origin.into_iter().map(finding).collect()
}

fn install_scripts(context: &Context, packages: &[Fresh]) -> Option<Finding> {
    let scripted: Vec<&Fresh> = packages
        .iter()
        .filter(|f| f.package.install_script)
        .collect();
    let names = unique(scripted.iter().map(|f| full_name(f.package)));
    let (runs, installed) = if names.len() == 1 {
        ("runs", "it is")
    } else {
        ("run", "they are")
    };
    (!names.is_empty()).then(|| Finding {
        level: Level::Check,
        kind: FindingKind::InstallScript,
        about: "packages".into(),
        text: format!(
            "{} (npm) {runs} a script when {installed} installed",
            listed(&names)
        ),
        advice: CHECK_SCRIPT,
        calls: in_order(scripted.iter().flat_map(|f| evidence(context, f)).collect()),
        paths: all_paths(&scripted),
    })
}

/// Install scripts and registries a manifest sets, unless a later change set
/// took them back.
fn project_settings(context: &Context, differences: &[Difference]) -> Vec<Finding> {
    let mut found = Vec::new();
    for d in differences {
        let last = differences.iter().rev().find(|x| x.path == d.path);
        let last = last.unwrap_or(d);
        let calls = in_order(edits(context, d.ecosystem, &[&d.path]));
        for (name, command) in &d.scripts {
            if last.scripts_now.get(name) != Some(command) {
                continue;
            }
            found.push(Finding {
                level: Level::Check,
                kind: FindingKind::InstallScript,
                about: format!("{} {name}", d.path),
                text: format!(
                    "{} now runs a command on every install ({name}): {}",
                    shown(&d.path),
                    shown(command)
                ),
                advice: "Read the command before anyone installs this project.",
                calls: calls.clone(),
                paths: vec![d.path.clone()],
            });
        }
        for registry in &d.registries {
            if last.registries_now.contains(registry) {
                found.push(registry_finding(
                    registry,
                    calls.clone(),
                    vec![d.path.clone()],
                ));
            }
        }
    }
    found
}

/// One note per ecosystem, however many packages.
fn notes(context: &Context, packages: &[Fresh]) -> Vec<Finding> {
    let mut by_ecosystem: BTreeMap<Ecosystem, Vec<&Fresh>> = BTreeMap::new();
    for f in packages {
        // The project's own folders are not brought in from anywhere.
        if !matches!(&f.package.origin, Origin::Path(p) if !leaves_project(p)) {
            by_ecosystem.entry(f.file.ecosystem).or_default().push(f);
        }
    }
    let note = |(ecosystem, group): (Ecosystem, Vec<&Fresh>)| {
        let names = |wanted: fn(&Fresh) -> bool| {
            let group = group.iter().filter(|f| wanted(f));
            unique(group.map(|f| f.package.name.clone()))
        };
        let direct = names(|f| f.added && f.package.direct);
        let indirect = names(|f| f.added && !f.package.direct).len();
        let updated = names(|f| !f.added);
        let mut parts = Vec::new();
        if !direct.is_empty() {
            parts.push(format!("new: {}", listed(&direct)));
        }
        if indirect > 0 {
            parts.push(format!("{indirect} indirect"));
        }
        if !updated.is_empty() {
            parts.push(format!("changed version or origin: {}", listed(&updated)));
        }
        let mut calls = installs(context, ecosystem, None);
        let paths = all_paths(&group);
        let named: Vec<&str> = paths.iter().map(String::as_str).collect();
        calls.extend(edits(context, ecosystem, &named));
        Finding {
            level: Level::Note,
            kind: FindingKind::NewPackages,
            about: ecosystem.name().into(),
            text: format!("{} packages, {}", ecosystem.name(), parts.join("; ")),
            advice: CHECK_NEW,
            calls: in_order(calls),
            paths,
        }
    };
    by_ecosystem.into_iter().map(note).collect()
}
