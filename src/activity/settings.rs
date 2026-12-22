//! Claude Code settings: hook status, install and uninstall.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};

use super::EVENTS;
use super::reader::check_path;
use crate::error::{Error, Result};
use crate::store::Repo;

pub const HOOK_COMMAND: &str = "saw-my-agent hook";
const GLOBAL_COMMAND: &str = "saw-my-agent hook --global";
/// Larger settings files are neither read nor written.
const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;

#[derive(Serialize)]
pub struct HookStatus {
    pub local: &'static str,
    pub global: &'static str,
}

pub fn hook_status(start: &Path) -> HookStatus {
    let local = Repo::open(start)
        .ok()
        .map(|repo| repo.root().join(".claude"));
    let global = global_dir();
    HookStatus {
        local: local.map_or("unavailable", |dir| {
            inspect_settings(&dir, "settings.local.json", HOOK_COMMAND)
        }),
        global: global.map_or("unavailable", |dir| {
            inspect_settings(&dir, "settings.json", GLOBAL_COMMAND)
        }),
    }
}

fn global_dir() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) => Some(PathBuf::from(dir)).filter(|p| p.is_absolute()),
        None => std::env::home_dir().map(|home| home.join(".claude")),
    }
}

fn inspect_settings(dir: &Path, name: &str, command: &str) -> &'static str {
    let bytes = match settings_bytes(&dir.join(name)) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return "absent",
        Err(_) => return "invalid",
    };
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|root| hook_coverage(&root, command))
        .unwrap_or("invalid")
}

type Scan = (bool, bool, Vec<&'static str>);

/// Own-command found, other-scope command found, events fully covered.
pub(super) fn scan(root: &Value, command: &str) -> Option<Scan> {
    let Some(hooks) = root.as_object()?.get("hooks") else {
        return Some((false, false, Vec::new()));
    };
    let hooks = hooks.as_object()?;
    let (mut found, mut other, mut covered) = (false, false, Vec::new());
    for event in EVENTS {
        let Some(groups) = hooks.get(event) else {
            continue;
        };
        let mut complete = false;
        for group in groups.as_array()? {
            let unrestricted = match group.get("matcher") {
                None => true,
                Some(m) => matches!(m.as_str()?, "" | "*"),
            };
            for handler in group.get("hooks")?.as_array()? {
                if handler.get("type")?.as_str()? != "command" {
                    continue;
                }
                let cmd = handler.get("command")?.as_str()?;
                if cmd == command {
                    found = true;
                    complete |= unrestricted && handler.get("if").is_none();
                } else if matches!(cmd, HOOK_COMMAND | GLOBAL_COMMAND) {
                    other = true;
                }
            }
        }
        if complete {
            covered.push(event);
        }
    }
    Some((found, other, covered))
}

fn hook_coverage(root: &Value, command: &str) -> Option<&'static str> {
    let (found, other, covered) = scan(root, command)?;
    Some(if !found {
        if other { "wrong_scope" } else { "absent" }
    } else if covered.len() == EVENTS.len()
        && root.get("disableAllHooks") != Some(&Value::Bool(true))
    {
        "installed"
    } else {
        "partial"
    })
}

/// The Claude Code settings that make every tool call reach `saw-my-agent hook`.
pub fn hook_config(global: bool) -> Value {
    scoped_config(if global { GLOBAL_COMMAND } else { HOOK_COMMAND })
}

fn scoped_config(command: &str) -> Value {
    let entry = json!([{ "hooks": [{ "type": "command", "command": command }] }]);
    let mut config = json!({"hooks":{}});
    for event in EVENTS {
        config["hooks"][event] = entry.clone();
    }
    config
}

#[derive(Debug, Serialize)]
pub struct HookChange {
    pub changed: usize,
    pub applied: bool,
    pub backup: Option<PathBuf>,
}

fn settings_error(what: &str) -> Error {
    Error::Operational(format!("Claude settings: {what}"))
}

pub(super) fn edit_hooks(root: &mut Value, uninstall: bool, command: &str) -> Result<usize> {
    hook_coverage(root, command).ok_or_else(|| settings_error("invalid hook structure"))?;
    let config = scoped_config(command);
    let mut changed = 0;
    for event in EVENTS {
        let canonical = &config["hooks"][event][0];
        if uninstall && root["hooks"].get(event).is_none() {
            continue;
        }
        if root.get("hooks").is_none() {
            root["hooks"] = json!({});
        }
        if root["hooks"].get(event).is_none() {
            root["hooks"][event] = json!([]);
        }
        let list = root["hooks"][event]
            .as_array_mut()
            .ok_or_else(|| settings_error("invalid event list"))?;
        let mut present = false;
        for group in list.iter() {
            for handler in group["hooks"]
                .as_array()
                .ok_or_else(|| settings_error("invalid group"))?
            {
                if handler["command"] != command {
                    if matches!(
                        handler["command"].as_str(),
                        Some(HOOK_COMMAND | GLOBAL_COMMAND)
                    ) {
                        return Err(settings_error(
                            "hook belongs to another scope; review manually",
                        ));
                    }
                    continue;
                }
                if handler != &canonical["hooks"][0]
                    || group.as_object().is_none_or(|obj| obj.len() != 1)
                    || present
                {
                    return Err(settings_error(
                        "customized or duplicate saw-my-agent hook; review manually",
                    ));
                }
                present = true;
            }
        }
        if uninstall && present {
            list.retain_mut(|group| {
                if group == canonical {
                    return false;
                }
                if let Some(handlers) = group["hooks"].as_array_mut() {
                    handlers.retain(|h| h != &canonical["hooks"][0]);
                }
                true
            });
            if list.is_empty() {
                root["hooks"].as_object_mut().unwrap().remove(event);
            }
            changed += 1;
        } else if !uninstall && !present {
            list.push(canonical.clone());
            changed += 1;
        }
    }
    if uninstall && changed > 0 && root["hooks"].as_object().is_some_and(|map| map.is_empty()) {
        root.as_object_mut().unwrap().remove("hooks");
    }
    Ok(changed)
}

pub(super) fn settings_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    use std::io::Read;
    let dir = path
        .parent()
        .ok_or_else(|| settings_error("missing parent"))?;
    check_path(dir, true)
        .and_then(|_| check_path(path, false))
        .map_err(|e| settings_error(&e.to_string()))?;
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io("opening Claude settings", e)),
    };
    let mut data = Vec::new();
    file.take(MAX_SETTINGS_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|e| Error::io("reading Claude settings", e))?;
    if data.len() as u64 > MAX_SETTINGS_BYTES {
        return Err(settings_error("file exceeds 1 MiB"));
    }
    Ok(Some(data))
}

pub(super) fn replace_settings(path: &Path, original: Option<&[u8]>, data: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| settings_error("missing parent"))?;
    if data.len() as u64 > MAX_SETTINGS_BYTES {
        return Err(settings_error("updated file exceeds 1 MiB"));
    }
    fs::create_dir_all(dir).map_err(|e| Error::io("creating Claude directory", e))?;
    check_path(dir, true).map_err(|e| settings_error(&e.to_string()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .map_err(|e| Error::io("staging Claude settings", e))?;
    tmp.write_all(data)
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|e| Error::io("writing Claude settings", e))?;
    if settings_bytes(path)?.as_deref() != original {
        return Err(settings_error("file changed during update; retry"));
    }
    if original.is_some() {
        let permissions = fs::symlink_metadata(path)
            .map_err(|e| Error::io("checking settings permissions", e))?
            .permissions();
        if permissions.readonly() {
            return Err(settings_error("file is read-only"));
        }
        tmp.as_file()
            .set_permissions(permissions)
            .map_err(|e| Error::io("preserving settings permissions", e))?;
        tmp.persist(path)
    } else {
        tmp.persist_noclobber(path)
    }
    .map_err(|e| Error::io("replacing Claude settings", e.error))?;
    Ok(())
}

pub fn change_hook(repo: &Repo, uninstall: bool, apply: bool) -> Result<HookChange> {
    let path = repo.root().join(".claude/settings.local.json");
    change_settings(&path, repo.saw_dir(), HOOK_COMMAND, uninstall, apply)
}

pub fn change_global_hook(uninstall: bool, apply: bool) -> Result<HookChange> {
    let dir = global_dir()
        .ok_or_else(|| settings_error("missing absolute Claude configuration directory"))?;
    for parent in dir.ancestors() {
        check_path(parent, true).map_err(|e| settings_error(&e.to_string()))?;
    }
    change_settings(
        &dir.join("settings.json"),
        &dir.join("saw-my-agent"),
        GLOBAL_COMMAND,
        uninstall,
        apply,
    )
}

fn change_settings(
    path: &Path,
    saw: &Path,
    command: &str,
    uninstall: bool,
    apply: bool,
) -> Result<HookChange> {
    let original = settings_bytes(path)?;
    let mut root = match &original {
        Some(bytes) => serde_json::from_slice(bytes).map_err(|_| settings_error("invalid JSON"))?,
        None => json!({}),
    };
    let changed = edit_hooks(&mut root, uninstall, command)?;
    let mut report = HookChange {
        changed,
        applied: false,
        backup: None,
    };
    if !apply || changed == 0 {
        return Ok(report);
    }
    check_path(saw, true)
        .and_then(|_| check_path(&saw.join("lock"), false))
        .map_err(|e| settings_error(&e.to_string()))?;
    let _lock = crate::lock::Lock::acquire(saw)?;
    if let Some(bytes) = &original {
        let mut backup = tempfile::Builder::new()
            .prefix("claude-settings-")
            .suffix(".bak")
            .tempfile_in(saw)
            .map_err(|e| Error::io("creating settings backup", e))?;
        backup
            .write_all(bytes)
            .and_then(|_| backup.as_file().sync_all())
            .map_err(|e| Error::io("writing settings backup", e))?;
        report.backup = Some(
            backup
                .keep()
                .map_err(|e| Error::io("saving settings backup", e.error))?
                .1,
        );
    }
    let mut data = serde_json::to_vec_pretty(&root)?;
    data.push(b'\n');
    replace_settings(path, original.as_deref(), &data)?;
    report.applied = true;
    Ok(report)
}
