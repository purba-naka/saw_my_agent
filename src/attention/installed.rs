//! What is in the project's `node_modules` now. Git ignores that folder, so a
//! package can be there without any manifest or lockfile saying so.

use std::fs;
use std::io::Read;
use std::path::Path;

use serde_json::Value;

const MAX_PACKAGE_JSON_BYTES: u64 = 1024 * 1024;

pub(super) struct Installed {
    pub version: Option<String>,
    /// npm runs something of this package when it is installed.
    pub install_script: bool,
}

/// Names come from recorded commands, so nothing may lead out of the folder.
fn is_package_name(name: &str) -> bool {
    let part = |p: &str| {
        let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~');
        !p.is_empty() && !p.starts_with('.') && p.chars().all(allowed)
    };
    match name.strip_prefix('@').and_then(|n| n.split_once('/')) {
        Some((scope, name)) => part(scope) && part(name),
        None => part(name),
    }
}

/// Read-only. `None` when the package is not there or cannot be read.
pub(super) fn find(root: &Path, name: &str) -> Option<Installed> {
    if !is_package_name(name) {
        return None;
    }
    let folder = root.join("node_modules").join(name);
    let mut text = String::new();
    let path = folder.join("package.json");
    if !fs::metadata(&path).ok()?.is_file() {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    file.take(MAX_PACKAGE_JSON_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    let manifest: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let scripts = ["preinstall", "install", "postinstall"];
    let scripted = scripts.iter().any(|s| manifest["scripts"][*s].is_string());
    Some(Installed {
        version: manifest["version"].as_str().map(str::to_owned),
        // npm builds a package with this file even without a script.
        install_script: scripted || folder.join("binding.gyp").exists(),
    })
}

/// Whether `npx <name>` runs the project's own copy.
pub(super) fn has_command(root: &Path, name: &str) -> bool {
    is_package_name(name) && root.join("node_modules/.bin").join(name).exists()
}
