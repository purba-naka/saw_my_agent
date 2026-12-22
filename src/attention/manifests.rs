//! Which packages a manifest or lockfile lists, and what is new in one.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::origins::{self, Ecosystem, Origin};
use super::toml;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Package {
    pub name: String,
    /// The locked version, or the requirement in a manifest.
    pub version: Option<String>,
    pub origin: Origin,
    /// npm runs a script of this package when it is installed.
    pub install_script: bool,
    /// Asked for by the project itself, not by another package.
    pub direct: bool,
}

#[derive(Debug)]
pub(super) struct Manifest {
    ecosystem: Ecosystem,
    lock: bool,
    packages: Vec<Package>,
    /// Scripts npm runs by itself on install.
    scripts: BTreeMap<String, String>,
    registries: BTreeSet<String>,
}

/// What a new version of a file adds.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Difference {
    /// Which change set of the session, in order.
    pub set: usize,
    pub path: String,
    pub ecosystem: Ecosystem,
    pub lock: bool,
    pub added: Vec<Package>,
    /// Known before, now in another version or from another place.
    pub updated: Vec<Package>,
    pub scripts: Vec<(String, String)>,
    pub registries: Vec<String>,
    /// All that the new content holds, to see whether a later change set took
    /// something back.
    pub scripts_now: BTreeMap<String, String>,
    pub registries_now: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Kind {
    PackageJson,
    PackageLock,
    CargoToml,
    CargoLock,
    UvLock,
    PyProject,
    Requirements,
    /// Lists packages, but in a format that is not read.
    Unread,
}

impl Kind {
    pub fn ecosystem(self) -> Option<Ecosystem> {
        match self {
            Kind::PackageJson | Kind::PackageLock => Some(Ecosystem::Npm),
            Kind::CargoToml | Kind::CargoLock => Some(Ecosystem::Cargo),
            Kind::UvLock | Kind::PyProject | Kind::Requirements => Some(Ecosystem::Python),
            Kind::Unread => None,
        }
    }
}

pub(super) fn kind(path: &str) -> Option<Kind> {
    let name = path.rsplit('/').next().unwrap_or(path);
    Some(match name {
        "package.json" => Kind::PackageJson,
        "package-lock.json" | "npm-shrinkwrap.json" => Kind::PackageLock,
        "Cargo.toml" => Kind::CargoToml,
        "Cargo.lock" => Kind::CargoLock,
        "uv.lock" => Kind::UvLock,
        "pyproject.toml" => Kind::PyProject,
        "pnpm-lock.yaml" | "yarn.lock" | "bun.lock" | "bun.lockb" | "poetry.lock" | "pdm.lock"
        | "Pipfile" | "Pipfile.lock" | "go.mod" | "go.sum" | "Gemfile" | "Gemfile.lock"
        | "composer.json" | "composer.lock" => Kind::Unread,
        _ if requirements_file(path, name) => Kind::Requirements,
        _ => return None,
    })
}

/// `requirements-dev.txt`, `dev-requirements.in`, `requirements/dev.txt`.
fn requirements_file(path: &str, name: &str) -> bool {
    let known = name.contains("requirements") || name.starts_with("constraints");
    let folder =
        path == format!("requirements/{name}") || path.ends_with(&format!("/requirements/{name}"));
    (known || folder) && (name.ends_with(".txt") || name.ends_with(".in"))
}

/// `None` when the content is not what this kind of file should hold.
pub(super) fn read(kind: Kind, bytes: &[u8]) -> Option<Manifest> {
    let text = std::str::from_utf8(bytes).ok()?;
    let text = text.trim_start_matches('\u{feff}');
    match kind {
        Kind::PackageJson => package_json(&serde_json::from_str(text).ok()?),
        Kind::PackageLock => package_lock(&serde_json::from_str(text).ok()?),
        Kind::CargoToml => Some(cargo_toml(text)),
        Kind::CargoLock => lock(Ecosystem::Cargo, text, |source| match source {
            Some(source) => origins::cargo_source(source),
            // Members of the workspace have no source.
            None => Origin::Path(".".into()),
        }),
        Kind::UvLock => lock(Ecosystem::Python, text, uv_source),
        Kind::PyProject => Some(pyproject(text)),
        Kind::Requirements => Some(requirements(text)),
        Kind::Unread => None,
    }
}

/// Names are compared the way each registry does. For npm `lodash.merge` and
/// `lodash-merge` are different packages.
pub(super) fn key(ecosystem: Ecosystem, name: &str) -> String {
    let name = name.to_lowercase();
    match ecosystem {
        Ecosystem::Npm => name,
        Ecosystem::Cargo => name.replace('_', "-"),
        Ecosystem::Python => name.replace(['_', '.'], "-"),
    }
}

/// The file is gone, and with it what it said.
pub(super) fn deleted(path: &str, ecosystem: Ecosystem) -> Difference {
    compare(path, None, &manifest(ecosystem, Vec::new()))
}

/// Paths in a manifest start at its own folder; the result starts at the top
/// of the project.
fn from_top(manifest_path: &str, mut package: Package) -> Package {
    if let Origin::Path(path) = &package.origin
        && !origins::is_absolute(path)
        && let Some((folder, _)) = manifest_path.rsplit_once('/')
    {
        let path = path.trim_start_matches("file:");
        package.origin = Origin::Path(format!("{folder}/{path}"));
    }
    package
}

pub(super) fn compare(path: &str, old: Option<&Manifest>, new: &Manifest) -> Difference {
    let before = old.map_or(&[][..], |m| &m.packages);
    let names: BTreeSet<String> = before.iter().map(|p| key(new.ecosystem, &p.name)).collect();
    let known: BTreeSet<_> = before
        .iter()
        .map(|p| (key(new.ecosystem, &p.name), &p.version, &p.origin))
        .collect();
    let changed = new
        .packages
        .iter()
        .filter(|p| !known.contains(&(key(new.ecosystem, &p.name), &p.version, &p.origin)))
        .cloned()
        .map(|p| from_top(path, p));
    let (updated, added) = changed.partition(|p| names.contains(&key(new.ecosystem, &p.name)));
    let scripts = new
        .scripts
        .iter()
        .filter(|(name, text)| old.is_none_or(|m| m.scripts.get(*name) != Some(text)))
        .map(|(name, text)| (name.clone(), text.clone()))
        .collect();
    let registries = new
        .registries
        .iter()
        .filter(|r| old.is_none_or(|m| !m.registries.contains(*r)))
        .cloned()
        .collect();
    Difference {
        set: 0,
        path: path.to_owned(),
        ecosystem: new.ecosystem,
        lock: new.lock,
        added,
        updated,
        scripts,
        registries,
        scripts_now: new.scripts.clone(),
        registries_now: new.registries.clone(),
    }
}

fn manifest(ecosystem: Ecosystem, packages: Vec<Package>) -> Manifest {
    Manifest {
        ecosystem,
        lock: false,
        packages,
        scripts: BTreeMap::new(),
        registries: BTreeSet::new(),
    }
}

fn wanted(name: &str, version: Option<&str>, origin: Origin) -> Package {
    Package {
        name: name.to_owned(),
        version: version.map(str::to_owned),
        origin,
        install_script: false,
        direct: true,
    }
}

const NPM_TABLES: [&str; 3] = ["dependencies", "devDependencies", "optionalDependencies"];
const NPM_SCRIPTS: [&str; 8] = [
    "preinstall",
    "install",
    "postinstall",
    "prepublish",
    "preprepare",
    "prepare",
    "postprepare",
    "dependencies",
];

fn package_json(v: &Value) -> Option<Manifest> {
    v.as_object()?;
    let mut packages = Vec::new();
    for (name, spec) in NPM_TABLES
        .iter()
        .filter_map(|t| v[*t].as_object())
        .flatten()
    {
        let spec = spec.as_str()?;
        let (real, origin) = match spec.starts_with("workspace:") {
            true => continue,
            false => match spec.strip_prefix("npm:") {
                Some(alias) => origins::requested(Ecosystem::Npm, alias),
                None => (name.clone(), origins::npm_spec(spec)),
            },
        };
        packages.push(wanted(&real, Some(spec), origin));
    }
    let mut found = manifest(Ecosystem::Npm, packages);
    for name in NPM_SCRIPTS {
        if let Some(text) = v["scripts"][name].as_str() {
            found.scripts.insert(name.to_owned(), text.to_owned());
        }
    }
    Some(found)
}

/// Lockfile versions 2 and 3; version 1 has no `packages`.
fn package_lock(v: &Value) -> Option<Manifest> {
    let entries = v["packages"].as_object()?;
    const FOLDER: &str = "node_modules/";
    // The project and its workspaces are the entries outside `node_modules`.
    let direct: BTreeSet<&str> = entries
        .iter()
        .filter(|(at, _)| !at.contains(FOLDER))
        .flat_map(|(_, e)| NPM_TABLES.iter().filter_map(|t| e[*t].as_object()))
        .flat_map(|table| table.keys().map(String::as_str))
        .collect();
    let mut packages = Vec::new();
    for (at, e) in entries {
        let Some((parent, folder)) = at.rsplit_once(FOLDER) else {
            continue;
        };
        if e["link"] == true {
            continue;
        }
        // Present when installed under another name.
        let name = e["name"].as_str().unwrap_or(folder);
        packages.push(Package {
            name: name.to_owned(),
            version: e["version"].as_str().map(str::to_owned),
            origin: e["resolved"]
                .as_str()
                .map_or(Origin::Unknown, |url| origins::npm_resolved(name, url)),
            install_script: e["hasInstallScript"] == true,
            direct: parent.is_empty() && direct.contains(folder),
        });
    }
    Some(Manifest {
        lock: true,
        ..manifest(Ecosystem::Npm, packages)
    })
}

fn uv_source(source: Option<&str>) -> Origin {
    let Some(source) = source else {
        return Origin::Unknown;
    };
    let value = |key| toml::inline_value(source, key).map(str::to_owned);
    if let Some(url) = value("registry") {
        if origins::is_default_registry(&url) {
            Origin::Registry
        } else {
            Origin::OtherRegistry(url)
        }
    } else if let Some(url) = value("git") {
        Origin::Git(url)
    } else if let Some(url) = value("url") {
        Origin::Url(url)
    } else {
        ["virtual", "editable", "directory", "path"]
            .into_iter()
            .find_map(value)
            .map_or(Origin::Unknown, Origin::Path)
    }
}

fn lock(
    ecosystem: Ecosystem,
    text: &str,
    origin: impl Fn(Option<&str>) -> Origin,
) -> Option<Manifest> {
    let locked = toml::locked(text);
    // Both formats always list at least the project itself.
    if locked.is_empty() {
        return None;
    }
    let (own, others): (Vec<_>, Vec<_>) = locked
        .into_iter()
        .map(|p| (origin(p.source.as_deref()), p))
        .partition(|(from, _)| matches!(from, Origin::Path(p) if !origins::leaves_project(p)));
    let direct: BTreeSet<String> = own.into_iter().flat_map(|(_, p)| p.dependencies).collect();
    let packages = others
        .into_iter()
        .map(|(origin, p)| Package {
            direct: direct.contains(&p.name),
            name: p.name,
            version: p.version,
            origin,
            install_script: false,
        })
        .collect();
    Some(Manifest {
        lock: true,
        ..manifest(ecosystem, packages)
    })
}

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

/// Whether `table` lists dependencies (`Some(None)`) or is one of them.
fn dependency_table(table: &str) -> Option<Option<&str>> {
    if table.ends_with("dependencies") {
        return Some(None);
    }
    if let Some((_, package)) = table.rsplit_once("dependencies.") {
        return Some(Some(package));
    }
    // `[patch.crates-io]`, `[patch."https://…"]`, `[patch.crates-io.x]`
    let registry = table.strip_prefix("patch.")?;
    let unquoted = registry.rsplit(['"', '\'']).next().unwrap_or(registry);
    Some(unquoted.split_once('.').map(|(_, package)| package))
}

fn cargo_toml(text: &str) -> Manifest {
    let mut packages: Vec<Package> = Vec::new();
    // `[dependencies.x]` and `x.git = "…"` spread one over several lines.
    let mut spread: BTreeMap<(String, String), String> = BTreeMap::new();
    for (table, name, value) in toml::entries(text) {
        let Some(package) = dependency_table(&table) else {
            continue;
        };
        let quoted = name.starts_with(['"', '\'']);
        let (package, field) = match (package, name.split_once('.')) {
            (Some(package), _) => (package, name.as_str()),
            (None, Some((package, field))) if !quoted => (package, field),
            (None, _) => {
                if !toml::inherits(&value) {
                    packages.push(table_dependency(toml::unquote(&name), &value));
                }
                continue;
            }
        };
        let of = (table.to_string(), toml::unquote(package).to_owned());
        let fields = spread.entry(of).or_default();
        fields.push_str(&format!("{field} = {value}, "));
    }
    // `workspace = true` repeats what the workspace lists.
    let spread = spread.iter().filter(|(_, fields)| !toml::inherits(fields));
    packages.extend(
        spread.map(|((_, name), fields)| table_dependency(name, &format!("{{ {fields} }}"))),
    );
    manifest(Ecosystem::Cargo, packages)
}

fn pyproject(text: &str) -> Manifest {
    let mut packages = Vec::new();
    let mut sources: BTreeMap<String, Origin> = BTreeMap::new();
    let mut registries = BTreeSet::new();
    for (table, name, value) in toml::entries(text) {
        let table = &*table;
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
                packages.push(wanted(&name, Some(&spec), origin));
            }
        } else if table == "tool.uv.sources" {
            let source = table_dependency(&name, &value);
            sources.insert(key(Ecosystem::Python, &name), source.origin);
        } else if table.starts_with("tool.poetry.") && table.ends_with("dependencies") {
            if name != "python" {
                packages.push(table_dependency(&name, &value));
            }
        } else if (matches!(table, "tool.uv.index" | "tool.poetry.source") && name == "url")
            || (table == "tool.uv" && name == "index-url")
        {
            registries.insert(toml::unquote(&value).to_owned());
        } else if table == "tool.uv" && name == "extra-index-url" {
            registries.extend(toml::strings(&value));
        }
    }
    for package in &mut packages {
        if let Some(origin) = sources.get(&key(Ecosystem::Python, &package.name)) {
            package.origin = origin.clone();
        }
    }
    registries.retain(|r| !origins::is_default_registry(r));
    Manifest {
        registries,
        ..manifest(Ecosystem::Python, packages)
    }
}

fn requirements(text: &str) -> Manifest {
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
            "" | "-e" | "--editable" if !value.is_empty() && !value.starts_with(['#', '-']) => {
                let (name, origin) = origins::python_requested(value);
                packages.push(wanted(&name, Some(value), origin));
            }
            _ => {}
        }
    }
    registries.retain(|r| !origins::is_default_registry(r));
    Manifest {
        registries,
        ..manifest(Ecosystem::Python, packages)
    }
}
