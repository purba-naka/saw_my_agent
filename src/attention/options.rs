//! Options of package managers that take a value, and words sorted by them.

use super::commands::{Step, push_registry};

/// Command-line words after the program, sorted into what matters here.
#[derive(Default)]
pub(super) struct Args {
    /// Words that are neither options nor their values.
    pub plain: Vec<String>,
    flags: Vec<String>,
    values: Vec<(String, String)>,
}

impl Args {
    /// `with_value` lists the options whose value is the next word.
    pub fn parse(words: &[String], with_value: &[&str]) -> Args {
        let mut args = Args::default();
        let mut words = words.iter();
        while let Some(word) = words.next() {
            if !word.starts_with('-') || word == "-" {
                args.plain.push(word.clone());
            } else if let Some((name, value)) = word.split_once('=') {
                args.values.push((name.to_owned(), value.to_owned()));
            } else if with_value.contains(&word.as_str()) {
                let value = words.next().cloned().unwrap_or_default();
                args.values.push((word.clone(), value));
            } else {
                args.flags.push(word.clone());
            }
        }
        args
    }

    pub fn has(&self, names: &[&str]) -> bool {
        self.flags.iter().any(|f| names.contains(&f.as_str()))
    }

    pub fn all(&self, names: &[&str]) -> impl Iterator<Item = &str> {
        let wanted = self.values.iter();
        let wanted = wanted.filter(move |(name, _)| names.contains(&name.as_str()));
        wanted.map(|(_, value)| value.as_str())
    }

    pub fn registries(&self, names: &[&str], found: &mut Vec<Step>) {
        for value in self.all(names) {
            push_registry(value, found);
        }
        // Packages may also be listed on a page or in a folder.
        for value in self.all(&["-f", "--find-links"]) {
            if value.contains("://") {
                push_registry(value, found);
            }
        }
    }
}

pub(super) const NODE_VALUES: [&str; 33] = [
    "--prefix",
    "-C",
    "--cwd",
    "--dir",
    "--registry",
    "--cache",
    "--loglevel",
    "--workspace",
    "--filter",
    "-F",
    "--tag",
    "--userconfig",
    "--omit",
    "--include",
    "--location",
    "--before",
    "--install-strategy",
    "--audit-level",
    "--node-options",
    "--network-timeout",
    "--fetch-timeout",
    "--fetch-retries",
    "--store-dir",
    "--virtual-store-dir",
    "--modules-dir",
    "--modules-folder",
    "--cache-folder",
    "--mutex",
    "--reporter",
    "--otp",
    "--_authToken",
    "--_auth",
    "--_password",
];

pub(super) const PIP_VALUES: [&str; 42] = [
    "-r",
    "--requirement",
    "--requirements",
    "-c",
    "--constraint",
    "--constraints",
    "--override",
    "-t",
    "--target",
    "-i",
    "--index-url",
    "--extra-index-url",
    "--index",
    "--default-index",
    "--index-strategy",
    "-f",
    "--find-links",
    "-p",
    "--python",
    "--python-version",
    "--python-platform",
    "--platform",
    "--implementation",
    "--abi",
    "--only-binary",
    "--no-binary",
    "--prefix",
    "--proxy",
    "--root",
    "--src",
    "--timeout",
    "--retries",
    "--trusted-host",
    "--cert",
    "--client-cert",
    "--cache-dir",
    "--log",
    "--report",
    "--progress-bar",
    "--upgrade-strategy",
    "--config-settings",
    "--link-mode",
];

/// What uv takes besides the options of pip.
const UV_VALUES: [&str; 29] = [
    "--env-file",
    "--directory",
    "--project",
    "--config-file",
    "--with-editable",
    "--with-requirements",
    "--exclude-newer",
    "--torch-backend",
    "-b",
    "--build-constraints",
    "--overrides",
    "-P",
    "--upgrade-package",
    "--reinstall-package",
    "--refresh-package",
    "--no-build-package",
    "--no-binary-package",
    "--resolution",
    "--prerelease",
    "--fork-strategy",
    "--keyring-provider",
    "--allow-insecure-host",
    "--config-setting",
    "--color",
    "--extra",
    "--group",
    "--only-group",
    "--no-group",
    "--package",
];

/// The options of pip and uv, and `more`.
pub(super) fn python_values(more: &[&'static str]) -> Vec<&'static str> {
    [&PIP_VALUES[..], &UV_VALUES, more].concat()
}

pub(super) const PIP_REGISTRIES: [&str; 5] = [
    "-i",
    "--index-url",
    "--extra-index-url",
    "--index",
    "--default-index",
];

pub(super) const CARGO_VALUES: [&str; 24] = [
    "--git",
    "--branch",
    "--tag",
    "--rev",
    "--path",
    "--features",
    "-F",
    "--version",
    "--vers",
    "--registry",
    "--index",
    "-p",
    "--package",
    "--manifest-path",
    "--rename",
    "--root",
    "--target",
    "--target-dir",
    "--bin",
    "--profile",
    "-j",
    "--jobs",
    "--config",
    "--color",
];
