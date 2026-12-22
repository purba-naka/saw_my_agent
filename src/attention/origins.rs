//! Where a package comes from, read from what a command, manifest or lockfile
//! says.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ecosystem {
    Npm,
    Python,
    Cargo,
}

impl Ecosystem {
    pub fn name(self) -> &'static str {
        match self {
            Ecosystem::Npm => "npm",
            Ecosystem::Python => "Python",
            Ecosystem::Cargo => "Cargo",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Origin {
    /// The ecosystem's usual public registry.
    Registry,
    OtherRegistry(String),
    Git(String),
    Url(String),
    Path(String),
    /// Not recorded, for example in a bundled or optional entry.
    Unknown,
}

const DEFAULT_REGISTRIES: [&str; 9] = [
    "registry.npmjs.org",
    "registry.yarnpkg.com",
    "pypi.org",
    "pypi.python.org",
    "files.pythonhosted.org",
    "index.crates.io",
    "crates.io",
    "crates-io",
    "github.com/rust-lang/crates.io-index",
];

/// Accepts a URL or, for Cargo, a registry name.
pub(super) fn is_default_registry(value: &str) -> bool {
    let value = value.trim().trim_matches(['"', '\'']);
    let rest = value.split_once("://").map_or(value, |(_, rest)| rest);
    let rest = rest.to_ascii_lowercase();
    DEFAULT_REGISTRIES
        .iter()
        .any(|known| match rest.strip_prefix(known) {
            Some(after) => after.is_empty() || after.starts_with(['/', '#', '?']),
            None => false,
        })
}

/// Absolute, or below the home folder.
pub(super) fn is_absolute(path: &str) -> bool {
    let path = path.trim_start_matches("file:");
    path.starts_with(['/', '\\', '~']) || path.as_bytes().get(1) == Some(&b':')
}

/// Whether a path given from the top of the project is not in it.
pub(super) fn leaves_project(path: &str) -> bool {
    if is_absolute(path) {
        return true;
    }
    let path = path.trim_start_matches("file:").replace('\\', "/");
    let mut depth = 0i32;
    for part in path.split('/') {
        depth += match part {
            "" | "." => 0,
            ".." => -1,
            _ => 1,
        };
        if depth < 0 {
            return true;
        }
    }
    false
}

/// Values in a query or fragment worth showing; any other may be a token.
const PLAIN_VALUES: [&str; 8] = [
    "rev",
    "tag",
    "branch",
    "ref",
    "subdirectory",
    "path",
    "egg",
    "sha256",
];

/// `text` with user names, passwords and query values taken out of its URLs.
pub(super) fn masked(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + 3);
        out.push_str(before);
        let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | ')');
        let url = &after[..after.find(ends).unwrap_or(after.len())];
        push_masked(&mut out, url);
        rest = &after[url.len()..];
    }
    out.push_str(rest);
    out
}

/// Like `masked`, for a value that is one address and nothing else, so that a
/// password may hold any character.
pub(super) fn masked_address(address: &str) -> String {
    if let Some(at) = address.find("://") {
        let (scheme, rest) = address.split_at(at + 3);
        let mut out = scheme.to_owned();
        push_masked(&mut out, rest);
        return out;
    }
    match address.split_once('@') {
        // `me:password@host/simple`, not `github:me/repo@1` or `git@host:repo`
        Some((user, host)) if user.contains(':') && !user.contains('/') => format!("***@{host}"),
        _ => address.to_owned(),
    }
}

/// `url` starts behind the `://`.
fn push_masked(out: &mut String, url: &str) {
    let host_end = url.find(['/', '?', '#']).unwrap_or(url.len());
    let (mut host, mut rest) = url.split_at(host_end);
    // `me:pass/word@host`: what stands behind the colon is not a port.
    let port = |c: char| c.is_ascii_digit();
    if !host.contains('@')
        && !host.starts_with('[')
        && host
            .split_once(':')
            .is_some_and(|(_, p)| !p.chars().all(port))
        && let Some((_, behind)) = url.rsplit_once('@')
    {
        out.push_str("***@");
        (host, rest) = behind.split_at(behind.find(['/', '?', '#']).unwrap_or(behind.len()));
    }
    match host.rsplit_once('@') {
        // `git@` is how SSH addresses are written, not a secret.
        Some((user, host)) if user != "git" => out.push_str(&format!("***@{host}")),
        _ => out.push_str(host),
    }
    let (address, fragment) = rest.split_at(rest.find('#').unwrap_or(rest.len()));
    match address.split_once('?') {
        Some((path, query)) => out.push_str(&format!("{path}?{}", masked_values(query, "***"))),
        None => out.push_str(address),
    }
    if let Some(fragment) = fragment.strip_prefix('#') {
        // Without a name it is a branch or commit.
        out.push_str(&format!("#{}", masked_values(fragment, fragment)));
    }
}

/// `a=1&b=2` with unknown values hidden; `bare` stands for one without a name.
fn masked_values(pairs: &str, bare: &str) -> String {
    let show = |pair: &str| match pair.split_once('=') {
        Some((name, _)) if PLAIN_VALUES.contains(&name) => pair.to_owned(),
        Some((name, _)) => format!("{name}=***"),
        None if pairs == pair => bare.to_owned(),
        None => "***".to_owned(),
    };
    pairs.split('&').map(show).collect::<Vec<_>>().join("&")
}

fn is_git(spec: &str) -> bool {
    let bare = spec.split(['#', '?']).next().unwrap_or(spec);
    [
        "git+",
        "git://",
        "git@",
        "ssh://",
        "github:",
        "gitlab:",
        "bitbucket:",
        "gist:",
    ]
    .iter()
    .any(|p| spec.starts_with(p))
        || (bare.contains("://") && bare.ends_with(".git"))
}

/// `Registry` for a version, range or tag.
pub(super) fn of_spec(spec: &str) -> Origin {
    let spec = spec.trim();
    if is_git(spec) {
        Origin::Git(spec.to_owned())
    } else if spec.contains("://") {
        Origin::Url(spec.to_owned())
    } else if spec.starts_with(['.', '/', '~']) && !spec.starts_with("~=") && spec.contains('/')
        || spec.starts_with("file:")
        || spec.starts_with("link:")
        || spec == "."
        || [".tgz", ".tar.gz", ".whl", ".zip"]
            .iter()
            .any(|e| spec.ends_with(e))
        || spec.contains('\\')
    {
        Origin::Path(spec.trim_start_matches("link:").to_owned())
    } else {
        Origin::Registry
    }
}

/// Name and origin of a package named on a command line.
pub(super) fn requested(ecosystem: Ecosystem, spec: &str) -> (String, Origin) {
    let spec = spec.trim();
    match ecosystem {
        Ecosystem::Npm => npm_requested(spec),
        Ecosystem::Python => python_requested(spec),
        Ecosystem::Cargo => {
            let name = match spec.contains("://") {
                true => spec,
                false => spec.split('@').next().unwrap_or(spec),
            };
            (name.to_owned(), of_spec(name))
        }
    }
}

fn npm_requested(spec: &str) -> (String, Origin) {
    if let Some(name) = spec.strip_prefix("jsr:") {
        return (npm_name(name).0.to_owned(), npm_spec(spec));
    }
    let origin = of_spec(spec);
    if origin != Origin::Registry {
        return (spec.to_owned(), origin);
    }
    let (name, version) = npm_name(spec);
    // An alias: the name behind `npm:` is what gets installed.
    if let Some(real) = version.strip_prefix("npm:") {
        let (name, version) = npm_name(real);
        return (name.to_owned(), npm_spec(version));
    }
    if version.is_empty() && !name.starts_with('@') {
        return (name.to_owned(), npm_spec(name));
    }
    (name.to_owned(), npm_spec(version))
}

/// Splits `@scope/name@version`.
fn npm_name(spec: &str) -> (&str, &str) {
    // The first character may be the `@` of a scope.
    let version_at = spec.char_indices().skip(1).find(|(_, c)| *c == '@');
    match version_at {
        Some((at, _)) => (&spec[..at], &spec[at + 1..]),
        None => (spec, ""),
    }
}

/// Like `of_spec`, with the forms only npm and its relatives know.
pub(super) fn npm_spec(spec: &str) -> Origin {
    if spec.starts_with("jsr:") {
        return Origin::OtherRegistry("https://jsr.io".into());
    }
    let origin = of_spec(spec);
    // `user/repo` or `user/repo#branch` is short for GitHub. `patch:…`,
    // `catalog:…` and the like stay with the registry.
    let repository = spec.split('#').next().unwrap_or(spec);
    if origin == Origin::Registry && !spec.contains(':') && repository.split('/').count() == 2 {
        return Origin::Git(format!("github:{spec}"));
    }
    origin
}

/// `name[extra]>=1 ; marker`, `name @ url`, or a bare URL.
pub(super) fn python_requested(spec: &str) -> (String, Origin) {
    let spec = spec.split(" #").next().unwrap_or(spec).trim();
    // `.[dev]` is the project itself with an extra.
    let spec = match spec.rsplit_once('[') {
        Some((path, extra)) if (path == "." || path.contains('/')) && extra.ends_with(']') => path,
        _ => spec,
    };
    if let Some((name, url)) = spec.split_once('@')
        && !name.contains(['/', ':'])
    {
        let url = url.split(" ;").next().unwrap_or(url).trim();
        let (name, _) = python_requested(name);
        // `uv add ruff@latest` names a version, not an address.
        return (name, of_spec(url));
    }
    let origin = of_spec(spec);
    if origin != Origin::Registry {
        return (spec.to_owned(), origin);
    }
    // `packages/core`: no name has a slash.
    let first = spec.split([' ', ';']).next().unwrap_or(spec);
    if first.contains('/') {
        return (first.to_owned(), Origin::Path(first.to_owned()));
    }
    let end = spec
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .unwrap_or(spec.len());
    (spec[..end].to_owned(), Origin::Registry)
}

/// The `resolved` field of an npm lockfile.
pub(super) fn npm_resolved(name: &str, url: &str) -> Origin {
    if is_git(url) {
        Origin::Git(url.to_owned())
    } else if url.starts_with("file:") {
        Origin::Path(url.to_owned())
    } else if is_default_registry(url) {
        Origin::Registry
    } else if let Some((host, _)) = url.split_once("/download/@")
        && host.contains("npm.pkg.github.com")
    {
        Origin::OtherRegistry(host.to_owned())
    } else if url.contains("/-/") {
        // Every npm registry serves packages below `/-/`.
        let base = url.split("/-/").next().unwrap_or(url);
        let base = base.strip_suffix(name).unwrap_or(base);
        Origin::OtherRegistry(base.to_owned())
    } else if url.contains("://") {
        Origin::Url(url.to_owned())
    } else {
        Origin::Unknown
    }
}

/// The `source` field of `Cargo.lock`.
pub(super) fn cargo_source(source: &str) -> Origin {
    let (kind, url) = source.split_once('+').unwrap_or(("", source));
    match kind {
        // Version 4 of the lockfile writes `feat%2Fx` for `feat/x`.
        "git" => Origin::Git(url.replace("%2F", "/")),
        _ if is_default_registry(url) => Origin::Registry,
        "registry" | "sparse" => Origin::OtherRegistry(url.to_owned()),
        _ => Origin::Unknown,
    }
}
