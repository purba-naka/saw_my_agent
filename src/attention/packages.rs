//! Findings that rest on manifests and lockfiles before and after.

use std::collections::{BTreeMap, BTreeSet};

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
            let path = path.split('@').next().unwrap_or(path);
            let url = format!("{host}/{path}");
            let url = url.trim_end_matches('/').trim_end_matches(".git");
            Some(
                url.replace("github:", "github.com/")
                    .replace("github.com:", "github.com/"),
            )
        }
        _ => None,
    };
    place(a).is_some_and(|a| Some(a) == place(b))
}

/// A manifest repeats with less detail what the lockfile of the same change
/// set says, so it only counts for packages that are not there.
fn fresh(differences: &[Difference]) -> Vec<Fresh<'_>> {
    let changed = |d: &Difference| {
        d.added
            .iter()
            .chain(&d.updated)
            .map(|p| key(d.ecosystem, &p.name))
            .collect()
    };
    let mut locked: BTreeMap<(usize, Ecosystem), BTreeSet<String>> = BTreeMap::new();
    for d in differences.iter().filter(|d| d.lock) {
        let names: BTreeSet<String> = changed(d);
        locked
            .entry((d.set, d.ecosystem))
            .or_default()
            .extend(names);
    }
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    for file in differences {
        let added = file.added.iter().map(|p| (p, true));
        for (package, added) in added.chain(file.updated.iter().map(|p| (p, false))) {
            let name = key(file.ecosystem, &package.name);
            let in_lock = locked
                .get(&(file.set, file.ecosystem))
                .is_some_and(|names| names.contains(&name));
            let same = (
                file.ecosystem,
                name,
                &package.version,
                &package.origin,
                package.install_script,
            );
            if (file.lock || !in_lock) && seen.insert(same) {
                found.push(Fresh {
                    file,
                    package,
                    added,
                });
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

/// Calls that edited a manifest or lockfile of `ecosystem`.
fn manifest_edits(context: &Context, ecosystem: Ecosystem) -> Vec<usize> {
    let of = |path: &str| manifests::kind(path).and_then(|k| k.ecosystem()) == Some(ecosystem);
    let files = context.files.iter().filter(|f| of(&f.path));
    files.flat_map(|f| f.edit_calls.clone()).collect()
}

/// The calls that can have brought `f` in. A direct package that no command
/// named must come from an edit; an indirect one from any install.
fn evidence(context: &Context, f: &Fresh) -> Vec<usize> {
    let ecosystem = f.file.ecosystem;
    let mut calls = installs(context, ecosystem, Some(f.package));
    if calls.is_empty() {
        calls = manifest_edits(context, ecosystem);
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
    found.extend(project_settings(differences));
    found.extend(notes(context, &packages));
    found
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
            paths: unique(group.iter().map(|f| f.file.path.clone())),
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
        paths: unique(scripted.iter().map(|f| f.file.path.clone())),
    })
}

/// Install scripts and registries a manifest sets, unless a later change set
/// took them back.
fn project_settings(differences: &[Difference]) -> Vec<Finding> {
    let mut found = Vec::new();
    for d in differences {
        let last = differences.iter().rev().find(|x| x.path == d.path);
        let last = last.unwrap_or(d);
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
                calls: Vec::new(),
                paths: vec![d.path.clone()],
            });
        }
        for registry in &d.registries {
            if last.registries_now.contains(registry) {
                found.push(registry_finding(registry, Vec::new(), vec![d.path.clone()]));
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
        calls.extend(manifest_edits(context, ecosystem));
        Finding {
            level: Level::Note,
            kind: FindingKind::NewPackages,
            about: ecosystem.name().into(),
            text: format!("{} packages, {}", ecosystem.name(), parts.join("; ")),
            advice: CHECK_NEW,
            calls: in_order(calls),
            paths: unique(group.iter().map(|f| f.file.path.clone())),
        }
    };
    by_ecosystem.into_iter().map(note).collect()
}
