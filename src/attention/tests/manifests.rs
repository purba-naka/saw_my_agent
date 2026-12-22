//! Manifests and lockfiles. The fixtures were written by npm 10.9.2,
//! cargo 1.99.1 and uv 0.11.9.

use super::super::manifests::{Difference, Kind, Package, compare, kind, read};
use super::super::origins::Origin;

fn difference(path: &str, old: Option<&str>, new: &str) -> Difference {
    let kind = kind(path).unwrap();
    let old = old.map(|text| read(kind, text.as_bytes()).unwrap());
    compare(path, old.as_ref(), &read(kind, new.as_bytes()).unwrap())
}

/// `name version` with `*` for a direct package, `!` for an install script
/// and the kind of origin unless it is the usual registry.
fn show(packages: &[Package]) -> Vec<String> {
    let show = |p: &Package| {
        let origin = match &p.origin {
            Origin::Registry => "",
            Origin::OtherRegistry(_) => " other",
            Origin::Git(_) => " git",
            Origin::Url(_) => " url",
            Origin::Path(_) => " path",
            Origin::Unknown => " ?",
        };
        let direct = if p.direct { "*" } else { "" };
        let script = if p.install_script { "!" } else { "" };
        let version = p.version.as_deref().unwrap_or("-");
        format!("{direct}{script}{} {version}{origin}", p.name)
    };
    packages.iter().map(show).collect()
}

#[test]
fn npm_lockfile() {
    let d = difference(
        "web/package-lock.json",
        Some(include_str!("fixtures/npm-before.lock.json")),
        include_str!("fixtures/npm-after.lock.json"),
    );
    let (platform, added): (Vec<_>, Vec<_>) = show(&d.added)
        .into_iter()
        .partition(|p| p.starts_with("@esbuild/"));
    assert_eq!(platform.len(), 23, "one per platform, all indirect");
    assert_eq!(added, ["*!esbuild 0.21.5", "*left-pad 1.3.0"]);
    // `is-number` was an indirect package before; now it also comes from Git.
    assert_eq!(show(&d.updated), ["*is-number 7.0.0 git", "*is-odd 3.0.1"]);
    assert!(d.lock);
}

#[test]
fn cargo_lockfile() {
    let d = difference(
        "Cargo.lock",
        Some(include_str!("fixtures/cargo-before.lock")),
        include_str!("fixtures/cargo-after.lock"),
    );
    assert_eq!(
        show(&d.added),
        [
            "*itoa 1.0.11 git",
            "proc-macro2 1.0.107",
            "quote 1.0.47",
            "*serde 1.0.230",
            "serde_core 1.0.230",
            "serde_derive 1.0.230",
            "syn 3.0.10",
            "unicode-ident 1.0.27",
        ]
    );
    assert_eq!(show(&d.updated), ["*cfg-if 1.0.4"]);
}

#[test]
fn uv_lockfile_and_project() {
    let d = difference(
        "uv.lock",
        Some(include_str!("fixtures/uv-before.lock")),
        include_str!("fixtures/uv-after.lock"),
    );
    assert_eq!(
        show(&d.added),
        [
            "anyio 4.16.0",
            "certifi 2026.11.20",
            "h11 0.16.0",
            "httpcore 1.0.9",
            "*httpx 0.29.0",
            "*six 1.16.0 git",
            "typing-extensions 4.16.0",
        ]
    );
    assert_eq!(show(&d.updated), ["*idna 3.7"]);

    let d = difference(
        "pyproject.toml",
        None,
        include_str!("fixtures/uv-after.pyproject.toml"),
    );
    assert_eq!(
        show(&d.added),
        ["*httpx httpx>=0.29.0", "*idna idna==3.7", "*six six git"]
    );
}

#[test]
fn the_same_file_brings_nothing_new() {
    for (path, text) in [
        (
            "package-lock.json",
            include_str!("fixtures/npm-after.lock.json"),
        ),
        ("Cargo.lock", include_str!("fixtures/cargo-after.lock")),
        ("uv.lock", include_str!("fixtures/uv-after.lock")),
    ] {
        let d = difference(path, Some(text), text);
        assert!(d.added.is_empty() && d.updated.is_empty(), "{path}");
        // Line endings do not count as a change.
        let d = difference(path, Some(text), &text.replace('\n', "\r\n"));
        assert!(d.added.is_empty() && d.updated.is_empty(), "{path} CRLF");
    }
}

#[test]
fn package_json_packages_and_scripts() {
    let old = r#"{"version":"1.0.0","dependencies":{"a":"^1"},"scripts":{"prepare":"husky"}}"#;
    let same =
        r#"{"version":"1.0.1","dependencies":{"a":"^1"},"scripts":{"prepare":"husky","test":"x"}}"#;
    let d = difference("package.json", Some(old), same);
    assert!(d.added.is_empty() && d.updated.is_empty() && d.scripts.is_empty());

    let new = r#"{"dependencies":{"a":"^1","b":"user/b","c":"npm:real@2","w":"workspace:*","l":"file:../l"},
        "scripts":{"prepare":"husky","postinstall":"node x.js"}}"#;
    let d = difference("package.json", Some(old), new);
    assert_eq!(
        show(&d.added),
        ["*b user/b git", "*real npm:real@2", "*l file:../l path"]
    );
    assert_eq!(d.scripts, [("postinstall".into(), "node x.js".into())]);
}

#[test]
fn cargo_toml_tables() {
    let text = r#"
[package]
name = "x" # not a dependency
version = "1"

[dependencies]
serde = { version = "1", features = [
    "derive",
] }
plain = "1" # comment
quoted-hash = { git = "https://h.example/#frag" }
local = { path = "../local" }
inherited.workspace = true
also = { workspace = true }

[target.'cfg(unix)'.dependencies]
libc = "0.2"

[dev-dependencies.spread]
version = "2"
git = "https://h.example/s"

[features]
default = ["serde"]
"#;
    let d = difference("Cargo.toml", None, text);
    let shown = show(&d.added);
    for expected in [
        "*serde 1",
        "*plain 1",
        "*quoted-hash - git",
        "*local - path",
        "*libc 0.2",
        "*spread 2 git",
    ] {
        assert!(
            shown.contains(&expected.to_owned()),
            "{expected}: {shown:?}"
        );
    }
    assert!(
        !shown
            .iter()
            .any(|p| p.contains("default") || p.contains("inherited"))
    );
}

#[test]
fn requirements_txt() {
    let text = "# c\n-r base.txt\n--extra-index-url https://r.example/simple\n-i https://pypi.org/simple\n\
        requests==2.0 \\\n    --hash=sha256:abc\nflask[async]>=3 ; python_version > '3'\n\
        -e git+https://h.example/p.git#egg=p\npkg @ https://h.example/p.whl\n-e .\n";
    let d = difference("requirements-dev.txt", None, text);
    let origins: Vec<_> = d.added.iter().map(|p| p.origin.clone()).collect();
    assert_eq!(d.added[0].name, "requests");
    assert_eq!(d.added[1].name, "flask");
    assert!(matches!(origins[2], Origin::Git(_)));
    assert_eq!(d.added[3].name, "pkg");
    assert!(matches!(origins[3], Origin::Url(_)));
    assert_eq!(d.registries, ["https://r.example/simple"]);
}

#[test]
fn unknown_content_is_not_read() {
    for (kind, text) in [
        (Kind::PackageJson, "[]"),
        (Kind::PackageJson, "{"),
        (
            Kind::PackageLock,
            r#"{"lockfileVersion":1,"dependencies":{}}"#,
        ),
        (Kind::CargoLock, "something else"),
        (Kind::UvLock, ""),
        (Kind::Unread, "a"),
    ] {
        assert!(read(kind, text.as_bytes()).is_none(), "{kind:?} {text}");
    }
    assert!(read(Kind::CargoToml, &[0xff, 0xfe]).is_none());
    assert_eq!(kind("a/pnpm-lock.yaml"), Some(Kind::Unread));
    assert_eq!(kind("src/main.rs"), None);
}

#[test]
fn uv_groups_are_direct() {
    let d = difference(
        "uv.lock",
        Some(include_str!("fixtures/uv-after.lock")),
        include_str!("fixtures/uv-dev.lock"),
    );
    assert_eq!(show(&d.added), ["*iniconfig 2.0.0"]);
}

#[test]
fn cargo_toml_in_other_layouts() {
    let text = r#"
[dependencies]
single = { git = 'https://h.example/x' }
dotted.git = "https://h.example/d"
also = { workspace = true }
[dependencies.inherited]
workspace = true
[patch.crates-io.serde]
git = "https://h.example/s"
[patch."https://github.com/a/b"]
c = { git = "https://h.example/c" }
"#;
    let d = difference("Cargo.toml", None, text);
    let mut shown = show(&d.added);
    shown.sort();
    assert_eq!(
        shown,
        ["*c - git", "*dotted - git", "*serde - git", "*single - git"]
    );
}

#[test]
fn lockfile_spacing_does_not_hide_a_package() {
    let lock =
        "[[package]] # c\nname=\"evil\"\nversion=\"1\"\nsource=\"git+https://h.example/x\"\n";
    let d = difference("Cargo.lock", None, lock);
    assert_eq!(show(&d.added), ["evil 1 git"]);
}

#[test]
fn paths_start_at_the_folder_of_the_manifest() {
    let origin = |path: &str, text: &str| difference(path, None, text).added[0].origin.clone();
    let sibling = "[dependencies]\nb = { path = \"../b\" }\n";
    assert_eq!(
        origin("crates/a/Cargo.toml", sibling),
        Origin::Path("crates/a/../b".into())
    );
    let shared = r#"{"dependencies":{"s":"file:../shared"}}"#;
    assert_eq!(
        origin("apps/web/package.json", shared),
        Origin::Path("apps/web/../shared".into())
    );
}

#[test]
fn npm_names_and_specs() {
    let old = r#"{"dependencies":{"lodash-merge":"1"}}"#;
    let new = r#"{"dependencies":{"lodash-merge":"1","lodash.merge":"1","j":"jsr:@std/path@1","p":"patch:x@npm%3A1#~/.yarn/p.patch","c":"catalog:"}}"#;
    let d = difference("package.json", Some(old), new);
    assert_eq!(
        show(&d.added),
        [
            "*c catalog:",
            "*j jsr:@std/path@1 other",
            "*lodash.merge 1",
            "*p patch:x@npm%3A1#~/.yarn/p.patch",
        ]
    );
}

#[test]
fn pyproject_groups_and_sources() {
    let text = r#"
[dependency-groups]
dev = [{include-group = "lint"}, "pytest"]
[project]
dependencies = ["x", "x ; python_version > '3'"]
[tool.uv]
index-url = "https://r.example/simple"
extra-index-url = ["https://s.example/simple", "https://pypi.org/simple"]
[tool.uv.sources]
x = [{ git = "https://h.example/x", marker = "y" }]
"#;
    let d = difference("pyproject.toml", None, text);
    let shown: Vec<_> = show(&d.added);
    assert!(shown.iter().all(|p| !p.contains("lint")), "{shown:?}");
    assert_eq!(
        shown.iter().filter(|p| p.ends_with("git")).count(),
        2,
        "{shown:?}"
    );
    assert_eq!(
        d.registries,
        ["https://r.example/simple", "https://s.example/simple"]
    );
}

#[test]
fn hostile_manifests_end_quickly() {
    let alias = format!(
        r#"{{"dependencies":{{"a":"{}"}}}}"#,
        "npm:a@".repeat(100_000)
    );
    read(Kind::PackageJson, alias.as_bytes()).unwrap();
    let open = format!("[dependencies]\nx = [{}", "\n".repeat(2_000_000));
    read(Kind::CargoToml, open.as_bytes()).unwrap();
    let table = format!("[{}]\n{}", "a".repeat(1_000_000), "a=1\n".repeat(200_000));
    read(Kind::CargoToml, table.as_bytes()).unwrap();
}
