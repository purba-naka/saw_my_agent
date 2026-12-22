//! Findings that rest on commands alone: downloads that were run, other
//! registries, and packages that were asked for.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::commands::Step;
use super::findings::{
    CHECK_NEW, CHECK_ORIGIN, CHECK_SCRIPT, in_order, listed, registry_finding, shown, unique,
    unusual,
};
use super::manifests::Difference;
use super::packages::same_package;
use super::{Context, Ecosystem, Finding, FindingKind, Level, Origin, Seen, installed, origins};

/// The checkout a call ran in, when its `node_modules` can be looked at. A race
/// attempt ran in a worktree of its own.
fn checkout(context: &Context, call: usize) -> Option<PathBuf> {
    let recorded = context.entries.get(call).and_then(|e| e.root.as_ref());
    let root = recorded.map_or_else(|| context.root.to_owned(), PathBuf::from);
    (!context.race).then_some(root)
}

/// An absolute path that is the project itself or a folder in it.
fn in_checkout(context: &Context, origin: &Origin) -> bool {
    let plain = |path: &str| {
        let path = path.trim_start_matches("file:").replace('\\', "/");
        let path = path.trim_end_matches('/').to_owned();
        if cfg!(windows) {
            path.to_lowercase()
        } else {
            path
        }
    };
    let Origin::Path(path) = origin else {
        return false;
    };
    let (path, root) = (plain(path), plain(&context.root.to_string_lossy()));
    let below = path.strip_prefix(&root);
    below.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub(super) fn from_steps(context: &Context, differences: &[Difference]) -> Vec<Finding> {
    let mut found = Vec::new();
    let piped = context.seen.iter().filter(|s| s.step == Step::PipedScript);
    let piped = in_order(piped.map(|s| s.call).collect());
    if !piped.is_empty() {
        found.push(Finding {
            level: Level::Check,
            kind: FindingKind::PipedScript,
            about: String::new(),
            text: "A script was downloaded and run without being saved first".into(),
            advice: "Open the address and read the script; it had your permissions.",
            calls: piped,
            paths: Vec::new(),
        });
    }
    let mut registries: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for Seen { call, step } in context.seen {
        if let Step::Registry(url) = step {
            registries.entry(url).or_default().push(*call);
        }
    }
    for (url, calls) in registries {
        found.push(registry_finding(url, in_order(calls), Vec::new()));
    }
    found.extend(install_requests(context, differences));
    found.extend(run_once(context));
    found
}

/// Installs asked for that no compared file confirms.
fn install_requests(context: &Context, differences: &[Difference]) -> Vec<Finding> {
    let changed = || {
        differences.iter().flat_map(|d| {
            let packages = d.added.iter().chain(&d.updated);
            packages.map(move |p| (d.ecosystem, p))
        })
    };
    let mut found: Vec<Finding> = Vec::new();
    let mut usual: BTreeMap<(Ecosystem, bool), (Vec<String>, Vec<usize>)> = BTreeMap::new();
    for Seen { call, step } in context.seen {
        let Step::Install {
            ecosystem,
            packages,
            global,
        } = step
        else {
            continue;
        };
        for p in packages {
            let confirmed =
                changed().any(|(e, known)| e == *ecosystem && same_package(e, p, known));
            if (confirmed && !global) || in_checkout(context, &p.origin) {
                continue;
            }
            let Some(origin) = unusual(&p.origin) else {
                let entry = usual.entry((*ecosystem, *global)).or_default();
                entry.0.push(p.name.clone());
                entry.1.push(*call);
                continue;
            };
            // Without a name the address is all there is to say.
            let name = match p.name.contains('/') && !p.name.starts_with('@') {
                true => "a package".to_owned(),
                false => shown(&p.name),
            };
            let eco = ecosystem.name();
            found.push(Finding {
                level: Level::Check,
                kind: FindingKind::PackageOrigin,
                about: format!("asked {eco} {name} {origin}"),
                text: format!("Asked to install {name} ({eco}) from {origin}"),
                advice: CHECK_ORIGIN,
                calls: vec![*call],
                paths: Vec::new(),
            });
        }
    }
    for ((ecosystem, global), (names, calls)) in usual {
        if ecosystem == Ecosystem::Npm && !global {
            found.extend(unlisted_scripts(context, &names, &calls));
        }
        let scope = if global { ", for all projects" } else { "" };
        let names = listed(&unique(names.into_iter()));
        found.push(Finding {
            level: Level::Note,
            kind: FindingKind::InstallRequest,
            about: format!("{} {global}", ecosystem.name()),
            text: format!("Asked to install{scope} ({}): {names}", ecosystem.name()),
            advice: CHECK_NEW,
            calls: in_order(calls),
            paths: Vec::new(),
        });
    }
    found
}

/// Parallel installs can drop a package from the lockfile and `--no-save`
/// never lists it, yet its script has run. `calls` belong to `names`.
fn unlisted_scripts(context: &Context, names: &[String], calls: &[usize]) -> Option<Finding> {
    let mut found = Vec::new();
    let mut found_calls = Vec::new();
    for (name, call) in names.iter().zip(calls) {
        let package = checkout(context, *call).and_then(|root| installed::find(&root, name));
        if let Some(package) = package.filter(|p| p.install_script) {
            let version = package.version.unwrap_or_default();
            found.push(format!("{name} {version}").trim_end().to_owned());
            found_calls.push(*call);
        }
    }
    let names = unique(found.into_iter());
    (!names.is_empty()).then(|| Finding {
        level: Level::Check,
        kind: FindingKind::InstallScript,
        about: "node_modules".into(),
        text: format!(
            "In node_modules, with a script that runs on install (npm): {}",
            listed(&names)
        ),
        advice: CHECK_SCRIPT,
        calls: in_order(found_calls),
        paths: Vec::new(),
    })
}

fn run_once(context: &Context) -> Vec<Finding> {
    let mut found = Vec::new();
    let mut names = Vec::new();
    let mut calls = Vec::new();
    for Seen { call, step } in context.seen {
        let Step::RunOnce { runner, package } = step else {
            continue;
        };
        let python = runner.starts_with("uv") || runner.starts_with("pipx");
        let ecosystem = if python {
            Ecosystem::Python
        } else {
            Ecosystem::Npm
        };
        let (_, origin) = origins::requested(ecosystem, package);
        if in_checkout(context, &origin) {
            continue;
        }
        // `npx ./tool.js` downloads nothing.
        if matches!(&origin, Origin::Path(p) if !origins::is_absolute(p)) {
            continue;
        }
        if let Some(origin) = unusual(&origin) {
            found.push(Finding {
                level: Level::Check,
                kind: FindingKind::PackageOrigin,
                about: format!("run {runner} {origin}"),
                text: format!("{runner} ran a package from {origin}"),
                advice: "Open the address and check who publishes it; it had your permissions.",
                calls: vec![*call],
                paths: Vec::new(),
            });
            continue;
        }
        // `npx tsc` runs the project's own copy when there is one.
        let own = !python
            && checkout(context, *call).is_some_and(|r| installed::has_command(&r, package));
        if !own {
            names.push(format!("{package} ({runner})"));
            calls.push(*call);
        }
    }
    if !names.is_empty() {
        found.push(Finding {
            level: Level::Note,
            kind: FindingKind::RunOnce,
            about: String::new(),
            text: format!(
                "Run without being part of the project: {}",
                listed(&unique(names.into_iter()))
            ),
            advice: "These are downloaded when they are not installed yet. Check that you know the names.",
            calls: in_order(calls),
            paths: Vec::new(),
        });
    }
    found
}
