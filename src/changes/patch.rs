//! Sanitized per-file patches for a `ChangeSet`.

use super::ChangeSet;
use crate::diff::Change;
use crate::error::{Error, Result, sanitize_diagnostic};
use crate::snapshot::short;
use crate::store::Repo;

/// Blobs above this size are not diffed inline.
const MAX_BLOB_BYTES: u64 = 512 * 1024;
/// Patch text kept per file after sanitizing.
const MAX_PATCH_BYTES: usize = 256 * 1024;

/// All-zero object ID: the side of an added or deleted file that has no blob.
fn is_zero(oid: &str) -> bool {
    oid.bytes().all(|b| b == b'0')
}

/// Path for a patch header line: every control character (newline and tab
/// included) is escaped so a name can never start a fake patch line.
fn header_path(path: &str) -> String {
    path.chars()
        .map(|c| {
            if c.is_control() {
                c.escape_unicode().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// Git's binary test: a NUL byte in the first 8000 bytes.
fn looks_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8000)].contains(&0)
}

/// Sanitized patch for one changed file. Large blobs and submodules are
/// described instead of diffed.
///
/// The two blob IDs are diffed directly, never a path: a pathspec would also
/// match a directory with the same name (file -> directory changes) and so
/// pull a whole subtree past the size cap. Git cannot diff against the
/// all-zero side of an added or deleted file, so that patch is built here
/// from the one blob.
pub fn file_patch(repo: &Repo, set: &ChangeSet, change: &Change) -> Result<String> {
    let (Some(from), Some(to)) = (&set.from, &set.to) else {
        return Err(Error::Operational(
            "changes are not known for this session".into(),
        ));
    };
    if change.old_mode == "160000" || change.new_mode == "160000" {
        return Ok("Submodule change: open the submodule to inspect it.".into());
    }
    let (old, new) = (change.old_oid.as_str(), change.new_oid.as_str());
    for oid in [old, new] {
        if is_zero(oid) {
            continue;
        }
        let size = repo.git().object_size(oid)?;
        if size > MAX_BLOB_BYTES {
            return Ok(format!(
                "File too large for an inline diff ({} KiB). Use: git diff {} {} -- <path>",
                size / 1024,
                short(from),
                short(to)
            ));
        }
    }
    let path = header_path(&change.path);
    let old_name = if is_zero(old) {
        "/dev/null".to_owned()
    } else {
        format!("a/{path}")
    };
    let new_name = if is_zero(new) {
        "/dev/null".to_owned()
    } else {
        format!("b/{path}")
    };
    let mut out = format!("diff --git a/{path} b/{path}\n");
    if is_zero(old) {
        out.push_str(&format!("new file mode {}\n", change.new_mode));
    } else if is_zero(new) {
        out.push_str(&format!("deleted file mode {}\n", change.old_mode));
    } else if change.old_mode != change.new_mode {
        out.push_str(&format!(
            "old mode {}\nnew mode {}\n",
            change.old_mode, change.new_mode
        ));
    }
    let binary = format!("Binary files {old_name} and {new_name} differ\n");
    let hunks = if is_zero(old) || is_zero(new) {
        let added = is_zero(old);
        let bytes = repo.git().blob_bytes(if added { new } else { old })?;
        if looks_binary(&bytes) {
            out.push_str(&binary);
            None
        } else {
            one_sided_hunk(&String::from_utf8_lossy(&bytes), added)
        }
    } else if old == new {
        // Mode-only change: the header above is the whole patch.
        None
    } else {
        let raw = repo.git().diff_blobs(old, new)?;
        let raw = String::from_utf8_lossy(&raw);
        // Git names blobs by ID in its own header; keep only from the
        // first hunk (or binary notice) on, under the path header above.
        let start = raw
            .split_inclusive('\n')
            .scan(0, |offset, line| {
                let at = *offset;
                *offset += line.len();
                Some((at, line))
            })
            .find(|(_, line)| line.starts_with("@@") || line.starts_with("Binary files "));
        match start {
            Some((_, line)) if line.starts_with("Binary files ") => {
                out.push_str(&binary);
                None
            }
            Some((at, _)) => Some(raw[at..].to_owned()),
            None => {
                return Err(Error::Operational(
                    "Git returned no patch for a reported change".into(),
                ));
            }
        }
    };
    if let Some(hunks) = hunks {
        out.push_str(&format!("--- {old_name}\n+++ {new_name}\n"));
        out.push_str(&hunks);
    }
    Ok(clean_patch(&out))
}

/// The single hunk of an added (`+`) or deleted (`-`) file; `None` for an
/// empty file, which Git also shows as a header only.
fn one_sided_hunk(text: &str, added: bool) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let (body, no_eol) = match text.strip_suffix('\n') {
        Some(body) => (body, false),
        None => (text, true),
    };
    let lines: Vec<&str> = body.split('\n').collect();
    let range = match lines.len() {
        1 => "1".to_owned(),
        n => format!("1,{n}"),
    };
    let (mut out, sign) = if added {
        (format!("@@ -0,0 +{range} @@\n"), '+')
    } else {
        (format!("@@ -{range} +0,0 @@\n"), '-')
    };
    for line in lines {
        out.push(sign);
        out.push_str(line);
        out.push('\n');
    }
    if no_eol {
        out.push_str("\\ No newline at end of file\n");
    }
    Some(out)
}

/// Drops the CR of CRLF line ends (otherwise shown escaped on every line),
/// then escapes the remaining control characters and caps the size.
fn clean_patch(text: &str) -> String {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    sanitize_diagnostic(&lines.join("\n"), MAX_PATCH_BYTES)
}

/// One patch line coloured like `git diff --color` would, for terminals.
pub fn patch_line_color(line: &str) -> Option<&'static str> {
    use crate::style;
    if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff --git") {
        Some(style::BOLD)
    } else if line.starts_with('+') {
        Some(style::GREEN)
    } else if line.starts_with('-') {
        Some(style::RED)
    } else if line.starts_with("@@") {
        Some(style::CYAN)
    } else {
        None
    }
}
