//! `hook`: install, inspect and serve the Claude Code hook, and serve Maki's.

use std::io::Read;
use std::path::Path;

use super::print_json;
use crate::cli::Cli;
use crate::error::Result;
use crate::store::Repo;

const MAX_HOOK_PAYLOAD_BYTES: u64 = 8 * 1024 * 1024;

// One parameter per command-line flag of this subcommand.
#[allow(clippy::too_many_arguments)]
pub(super) fn hook(
    cli: &Cli,
    start: &Path,
    global: bool,
    install: bool,
    uninstall: bool,
    apply: bool,
    print_config: bool,
    status: bool,
    maki: bool,
    payload_file: Option<&Path>,
) -> Result<i32> {
    if apply && !(uninstall || global && install) {
        return Err(crate::error::Error::Usage(
            "--apply requires --uninstall or --install --global".into(),
        ));
    }
    if status {
        let report = crate::activity::hook_status(start);
        if cli.json {
            print_json(&report, cli.json_envelope)?;
        } else {
            println!("Claude hook configuration (not a runtime check)");
            println!("Local:  {}", report.local);
            println!("Global: {}", report.global);
        }
        return Ok(i32::from(
            report.local == "invalid" || report.global == "invalid",
        ));
    }
    if print_config && maki {
        print!("{}", crate::activity::maki_plugin(global));
    } else if print_config {
        println!(
            "{}",
            serde_json::to_string_pretty(&crate::activity::hook_config(global))?
        );
    } else if install || uninstall {
        let scope = if global { "global" } else { "local" };
        let report = if global {
            crate::activity::change_global_hook(uninstall, apply)?
        } else {
            let repo = Repo::open(start)?;
            crate::activity::change_hook(&repo, uninstall, install || apply)?
        };
        if cli.json {
            print_json(&report, cli.json_envelope)?;
        } else if report.changed == 0 {
            println!(
                "{}",
                if install {
                    "Hook already installed."
                } else {
                    "No matching hook to remove."
                }
            );
        } else if !report.applied {
            println!(
                "Preview: {} {} {scope} hook(s). Repeat with --apply to confirm.",
                if install {
                    "install metadata-only"
                } else {
                    "remove"
                },
                report.changed
            );
        } else {
            println!(
                "{} {} {scope} hook(s).",
                if install { "Installed" } else { "Removed" },
                report.changed
            );
            if let Some(path) = report.backup {
                println!(
                    "Backup: {}",
                    crate::error::sanitize_diagnostic(&path.display().to_string(), 4096)
                );
            }
        }
    } else {
        // Called by the agent for every tool call: stay silent and never block
        // or fail it.
        let payload = match payload_file {
            Some(path) => read_payload_file(path),
            None => read_stdin(),
        };
        if maki {
            crate::activity::record_maki_events(&payload, start, global);
        } else {
            let _ = crate::activity::record_scoped_hook(&payload, start, global);
        }
    }
    Ok(0)
}

/// Keeps a capped payload, but reads to the end: closing stdin early would hand
/// the writing agent a broken pipe.
fn read_stdin() -> Vec<u8> {
    let mut payload = Vec::new();
    let mut stdin = std::io::stdin().lock();
    let _ = (&mut stdin)
        .take(MAX_HOOK_PAYLOAD_BYTES)
        .read_to_end(&mut payload);
    let _ = std::io::copy(&mut stdin, &mut std::io::sink());
    payload
}

/// Empty, which records nothing, when the file cannot be read.
fn read_payload_file(path: &Path) -> Vec<u8> {
    let mut payload = Vec::new();
    if let Ok(file) = std::fs::File::open(path) {
        let _ = file.take(MAX_HOOK_PAYLOAD_BYTES).read_to_end(&mut payload);
    }
    payload
}
