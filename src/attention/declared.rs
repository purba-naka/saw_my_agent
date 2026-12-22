//! What a project asks for: `Cargo.toml`, `pyproject.toml` and
//! `requirements.txt`.

use std::collections::{BTreeMap, BTreeSet};

use super::manifests::{Manifest, Package, key, manifest, wanted};
use super::origins::{self, Ecosystem, Origin};
use super::toml;

/// `"1"` or `{ version = "1", git = "…" }`; uv may list several of these.
fn table_dependency(name: &str, value: &str) -> Package {
    let value = value.trim_start_matches(['[', ' ']);
    let field = |key| toml::inline_value(value, key);
    let origin = if let Some(url) = field("git") {
        Origin::Git(url.to_owned())
    } else if let Some(url) = field("url") {
        Origin::Url(url.to_owned())
    } else if let Some(path) = field("path") {
        Origin::Path(path.to_owned())
    } else if let Some(registry) = field("registry").filter(|r| !origins::is_default_registry(r)) {
        Origin::OtherRegistry(registry.to_owned())
    } else {
        Origin::Registry
    };
    let plain = || (!value.starts_with('{')).then(|| toml::unquote(value));
    let version = field("version").or_else(plain);
    // `package = "real"` installs another name.
    wanted(field("package").unwrap_or(name), version, origin)
}

pub(super) fn cargo_toml(text: &str) -> Manifest {
    let is_list = |table: &[&str]| match table {
        // `[patch.crates-io]`, `[patch."https://…"]`
        ["patch", _] => true,
        [.., last] => last.ends_with("dependencies"),
        [] => false,
    };
    let mut packages = Vec::new();
    for (table, name, value) in toml::dependencies(text, is_list) {
        let listed = table.starts_with("patch.") || table.ends_with("dependencies");
        // `workspace = true` repeats what the workspace lists.
        if listed && !toml::inherits(&value) {
            packages.push(table_dependency(&name, &value));
        }
    }
    manifest(Ecosystem::Cargo, packages)
}

pub(super) fn pyproject(text: &str) -> Manifest {
    let is_list = |table: &[&str]| match table {
        ["tool", "uv", "sources"] => true,
        ["tool", "poetry", .., last] => last.ends_with("dependencies"),
        _ => false,
    };
    let mut packages = Vec::new();
    let mut sources: BTreeMap<String, Origin> = BTreeMap::new();
    let mut registries = BTreeSet::new();
    for (table, name, value) in toml::dependencies(text, is_list) {
        let table = table.as_str();
        let lists_packages = (table == "project" && name == "dependencies")
            || matches!(
                table,
                "project.optional-dependencies" | "dependency-groups" | "tool.uv.dev-dependencies"
            )
            || (table == "build-system" && name == "requires")
            || (table == "tool.uv" && name == "dev-dependencies");
        if lists_packages {
            for spec in toml::strings(&value) {
                let (name, origin) = origins::python_requested(&spec);
                packages.push(wanted(&name, Some(&compact(&spec)), origin));
            }
        } else if table == "tool.uv.sources" {
            let origin = match toml::inherits(&value) {
                // Another member of the workspace.
                true => Origin::Path(".".into()),
                false => table_dependency(&name, &value).origin,
            };
            sources.insert(key(Ecosystem::Python, &name), origin);
        } else if table.starts_with("tool.poetry.") && table.ends_with("dependencies") {
            if name != "python" {
                packages.push(table_dependency(&name, &value));
            }
        } else if (matches!(table, "tool.uv.index" | "tool.poetry.source") && name == "url")
            || (table == "tool.uv" && name == "index-url")
        {
            registries.insert(toml::unquote(&value).to_owned());
        } else if table == "tool.uv" && matches!(name.as_str(), "extra-index-url" | "find-links") {
            let urls = toml::strings(&value).into_iter();
            registries.extend(urls.filter(|u| u.contains("://")));
        }
    }
    for package in &mut packages {
        if let Some(origin) = sources.get(&key(Ecosystem::Python, &package.name)) {
            package.origin = origin.clone();
        }
    }
    registries.retain(|r| !origins::is_default_registry(r));
    let mut found = manifest(Ecosystem::Python, packages);
    found.registries = registries;
    found
}

/// A requirement without comments, hashes and optional blanks, so that only
/// its meaning counts as a change.
fn compact(spec: &str) -> String {
    let spec = spec.split(" #").next().unwrap_or(spec);
    let spec = spec.split(" --").next().unwrap_or(spec).trim();
    if spec.contains('/') {
        return spec.to_owned();
    }
    let (package, marker) = spec.split_once(';').unwrap_or((spec, ""));
    let package: String = package.split_whitespace().collect();
    match marker.trim() {
        "" => package,
        marker => format!("{package} ; {marker}"),
    }
}

/// `The system must…` in a file that lists requirements of another kind.
fn is_prose(line: &str, name: &str) -> bool {
    let rest = line.strip_prefix(name).unwrap_or_default().trim_start();
    rest.starts_with(|c: char| c.is_alphanumeric())
}

pub(super) fn requirements(text: &str) -> Manifest {
    let mut packages = Vec::new();
    let mut registries = BTreeSet::new();
    for line in text.lines() {
        let line = line.trim().trim_end_matches('\\').trim_end();
        let (option, value) = match line.split_once([' ', '=']) {
            Some((option, value)) if line.starts_with('-') => (option, value.trim()),
            _ => ("", line),
        };
        match option {
            "-i" | "--index-url" | "--extra-index-url" => {
                registries.insert(value.to_owned());
            }
            "-f" | "--find-links" if value.contains("://") => {
                registries.insert(value.to_owned());
            }
            "" | "-e" | "--editable" if !value.is_empty() && !value.starts_with(['#', '-']) => {
                let (name, origin) = origins::python_requested(value);
                if origin != Origin::Registry || !is_prose(value, &name) {
                    packages.push(wanted(&name, Some(&compact(value)), origin));
                }
            }
            _ => {}
        }
    }
    registries.retain(|r| !origins::is_default_registry(r));
    let mut found = manifest(Ecosystem::Python, packages);
    found.registries = registries;
    found
}
