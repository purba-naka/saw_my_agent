//! Findings of the second review of manifests and rules (after v0.6.0).

use serde_json::json;

use super::super::*;
use super::rules::{call, changed, run, session, shell, texts};
use crate::activity::Entry;

const CRATES: &str = "registry+https://github.com/rust-lang/crates.io-index";
const NO_LOCK: &str = r#"{"packages":{}}"#;

type File<'a> = (&'a str, Option<&'a str>, &'a str);

fn nothing(files: &[File]) {
    assert_eq!(texts(&run(Vec::new(), files)), Vec::<String>::new());
}

fn first(files: &[File]) -> String {
    texts(&run(Vec::new(), files)).swap_remove(0)
}

/// A lockfile with `foo` as a direct dependency.
fn npm_lock(version: &str, resolved: &str) -> String {
    format!(
        r#"{{"packages":{{"":{{"dependencies":{{"foo":"1"}}}},"node_modules/foo":{{"version":"{version}","resolved":"{resolved}"}}}}}}"#
    )
}

const FOO: &str = "https://registry.npmjs.org/foo/-/foo-1.tgz";
const EVIL: &str = "git+ssh://git@github.com/evil/foo.git#abc";

#[test]
fn what_the_lockfile_already_has_is_not_new() {
    let old = format!(
        "[[package]]\nname = \"a\"\nversion = \"0\"\n\n[[package]]\nname = \"serde\"\nversion = \"1\"\nsource = \"{CRATES}\"\n"
    );
    let new = format!(
        "{old}\n[[package]]\nname = \"b\"\nversion = \"0\"\ndependencies = [\n \"serde\",\n]\n"
    );
    let member = "[dependencies]\nserde = \"1\"\n";
    nothing(&[
        ("Cargo.lock", Some(&old), &new),
        ("crates/b/Cargo.toml", None, member),
    ]);
    // Moved to the workspace; the lockfile stays the same.
    nothing(&[
        (
            "Cargo.toml",
            Some(""),
            "[workspace.dependencies]\nserde = \"1\"\n",
        ),
        (
            "a/Cargo.toml",
            Some(member),
            "[dependencies]\nserde.workspace = true\n",
        ),
    ]);

    let old = r#"{"packages":{"packages/app":{},"packages/lib":{"name":"@me/lib"},"node_modules/@me/lib":{"resolved":"packages/lib","link":true}}}"#;
    let new = old.replace(
        r#""packages/app":{}"#,
        r#""packages/app":{"dependencies":{"@me/lib":"^1"}}"#,
    );
    nothing(&[
        ("package-lock.json", Some(old), &new),
        (
            "packages/app/package.json",
            Some("{}"),
            r#"{"dependencies":{"@me/lib":"^1"}}"#,
        ),
    ]);
    nothing(&[(
        "pyproject.toml",
        Some(""),
        "[project]\ndependencies = [\"mylib\"]\n[tool.uv.sources]\nmylib = { workspace = true }\n",
    )]);
}

#[test]
fn a_lockfile_does_not_speak_for_another_project() {
    let (old, new) = (npm_lock("1", FOO), npm_lock("2", FOO));
    let found = run(
        Vec::new(),
        &[
            ("web/package-lock.json", Some(&old), &new),
            (
                "api/package.json",
                Some("{}"),
                r#"{"dependencies":{"foo":"github:evil/foo"}}"#,
            ),
        ],
    );
    assert_eq!(
        texts(&found)[0],
        "!foo (npm) comes from a Git repository: github:evil/foo"
    );
    assert_eq!(found.findings[0].paths, ["api/package.json"]);

    // Not even for its own, when it says something else.
    let origin = first(&[
        ("package-lock.json", Some(&old), &new),
        (
            "package.json",
            Some("{}"),
            r#"{"dependencies":{"foo":"evil/foo"}}"#,
        ),
    ]);
    assert!(origin.contains("evil/foo"), "{origin}");
}

#[test]
fn every_affected_file_is_named() {
    let evil = npm_lock("1", EVIL);
    let found = run(
        Vec::new(),
        &[
            ("api/package-lock.json", Some(NO_LOCK), &evil),
            ("web/package-lock.json", Some(NO_LOCK), &evil),
        ],
    );
    assert_eq!(
        found.findings[0].paths,
        ["api/package-lock.json", "web/package-lock.json"]
    );
}

#[test]
fn a_dependency_counts_in_every_spelling() {
    for (path, text) in [
        (
            "pyproject.toml",
            "[project]\ndependencies = [\"evil\"]\n[tool.uv.sources.evil]\ngit = \"https://h.example/e\"\n",
        ),
        (
            "pyproject.toml",
            "[project]\ndependencies = [\"evil\"]\n[tool.uv.sources]\nevil.git = \"https://h.example/e\"\n",
        ),
        (
            "pyproject.toml",
            "[tool.poetry.dependencies.evil]\ngit = \"https://h.example/e\"\n",
        ),
        (
            "pyproject.toml",
            "[tool.poetry.group.dev.dependencies]\nevil = { git = \"https://h.example/e\" }\n",
        ),
        (
            "Cargo.toml",
            "dependencies.evil = { git = \"https://h.example/e\" }\n",
        ),
        (
            "Cargo.toml",
            "[target.'cfg(a.b)'.dependencies.evil]\ngit = \"https://h.example/e\"\n",
        ),
        (
            "Cargo.toml",
            "[workspace.dependencies]\nevil.git = \"https://h.example/e\"\n",
        ),
    ] {
        let found = first(&[(path, Some(""), text)]);
        assert!(
            found.starts_with("!evil") && found.ends_with("Git repository: https://h.example/e"),
            "{text}: {found}"
        );
    }
}

#[test]
fn only_the_edit_of_that_file_is_evidence() {
    let edit = |path: &str| call("Edit", json!({ "file_path": path }));
    let evil = r#"{"dependencies":{"foo":"evil/foo"}}"#;
    let found = run(
        vec![
            edit("/repo/web/package.json"),
            edit("/repo/api/package.json"),
        ],
        &[
            (
                "web/package.json",
                Some(r#"{"version":"1"}"#),
                r#"{"version":"2"}"#,
            ),
            ("api/package.json", Some("{}"), evil),
        ],
    );
    assert_eq!(found.findings[0].calls, [1]);

    let refused = Entry {
        ok: Some(false),
        ..edit("/repo/package.json")
    };
    let found = run(
        vec![refused, shell("node patch.js")],
        &[("package.json", Some("{}"), evil)],
    );
    assert_eq!(found.findings[0].calls, Vec::<usize>::new());

    let script = r#"{"scripts":{"postinstall":"node x.js"}}"#;
    let found = run(
        vec![edit("/repo/package.json")],
        &[("package.json", Some("{}"), script)],
    );
    assert_eq!(found.findings[0].calls, [0]);

    // An edit of the manifest is what changed the lockfile.
    let found = run(
        vec![edit("/repo/package.json")],
        &[("package-lock.json", Some(NO_LOCK), &npm_lock("1", EVIL))],
    );
    assert_eq!(found.findings[0].calls, [0]);
}

#[test]
fn spelling_is_not_a_change() {
    nothing(&[(
        "requirements.txt",
        Some("requests==2.0\nflask >= 3\n"),
        "requests==2.0  # via app\nflask>=3\n",
    )]);
    let without = r#"{"packages":{"node_modules/foo":{"version":"1"}}}"#;
    nothing(&[("package-lock.json", Some(without), &npm_lock("1", FOO))]);
    let git = |branch: &str| {
        format!(
            "[[package]]\nname = \"f\"\nversion = \"1\"\nsource = \"git+https://h.example/f?branch={branch}#abc\"\n"
        )
    };
    nothing(&[("Cargo.lock", Some(&git("feat/x")), &git("feat%2Fx"))]);
    nothing(&[(
        "docs/requirements.txt",
        None,
        "The system must log in users.\nIt should be fast.\n",
    )]);
}

#[test]
fn small_things_in_real_files() {
    let links = "a==1\n--find-links https://evil.example/w\n";
    assert_eq!(
        first(&[("requirements.txt", Some("a==1\n"), links)]),
        "!Packages are taken from another registry: https://evil.example/w"
    );
    // Installed below the workspace that asks for it.
    let nested = r#"{"packages":{"a":{"dependencies":{"foo":"2"}},"a/node_modules/foo":{"version":"2","resolved":"https://registry.npmjs.org/foo/-/foo-2.tgz"}}}"#;
    assert_eq!(
        first(&[("package-lock.json", Some(NO_LOCK), nested)]),
        "·npm packages, new: foo"
    );
    let github = npm_lock("1", "https://npm.pkg.github.com/download/@o/foo/1.0.0/abc");
    assert!(
        first(&[("package-lock.json", Some(NO_LOCK), &github)])
            .contains("another registry: https://npm.pkg.github.com")
    );
    let lock = npm_lock("1", "git+ssh://git@gitlab.com/evil/foo.git#abc");
    let found = run(
        vec![shell("npm install gitlab:evil/foo")],
        &[("package-lock.json", Some(NO_LOCK), &lock)],
    );
    assert_eq!(found.findings.len(), 2, "{:?}", texts(&found));
    assert_eq!(found.findings[0].calls, [0]);
}

#[test]
fn very_many_findings_end_quickly() {
    let lines = (0..100_000).map(|i| format!("-i https://h.example/{i}\n"));
    let text: String = lines.collect();
    let found = run(Vec::new(), &[("requirements.txt", None, &text)]);
    assert_eq!(found.findings.len(), 100);
    assert_eq!(
        found.not_checked[1],
        "99900 more finding(s) are not listed."
    );
}

#[test]
fn installed_packages_are_not_the_project() {
    let (sets, mut packages) = changed(&[("node_modules/x/.vscode/tasks.json", None, "{}")]);
    packages.installed = 3;
    let found = analyse(&session(Vec::new()), &sets, &packages, Path::new("/repo"));
    assert_eq!(texts(&found), Vec::<String>::new());
    assert!(found.not_checked[1].starts_with("3 package file(s) inside node_modules"));
}
