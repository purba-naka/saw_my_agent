use serde::Serialize;

use crate::error::{Error, Result};
use crate::git::Git;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Added,
    Modified,
    Deleted,
    TypeChanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    pub status: Status,
    pub path: String,
    pub old_mode: String,
    pub new_mode: String,
    pub old_oid: String,
    pub new_oid: String,
}

impl Change {
    pub fn letter(&self) -> char {
        match self.status {
            Status::Added => 'A',
            Status::Modified => 'M',
            Status::Deleted => 'D',
            Status::TypeChanged => 'T',
        }
    }
}

#[derive(Debug, Default, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct Counts {
    pub added: usize,
    pub modified: usize,
    pub deleted: usize,
}

pub fn counts(changes: &[Change]) -> Counts {
    let mut c = Counts::default();
    for ch in changes {
        match ch.status {
            Status::Added => c.added += 1,
            Status::Deleted => c.deleted += 1,
            Status::Modified | Status::TypeChanged => c.modified += 1,
        }
    }
    c
}

/// Changes needed to go from tree `a` to tree `b`. No rename detection.
pub fn diff_trees(git: &Git, a: &str, b: &str) -> Result<Vec<Change>> {
    let raw = git.run(&["diff-tree", "-r", "-z", "--no-renames", "--raw", a, b])?;
    parse_raw_z(&raw)
}

fn malformed(what: &str) -> Error {
    Error::Operational(format!("malformed diff-tree output: {what}"))
}

fn valid_mode(m: &str) -> bool {
    m.len() == 6 && m.bytes().all(|b| (b'0'..=b'7').contains(&b))
}

fn valid_oid(o: &str) -> bool {
    matches!(o.len(), 40 | 64) && o.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parses `diff-tree -r -z --raw --no-renames`: each record is
/// `:<mode> <mode> <oid> <oid> <status>\0<path>\0`. Framing is checked
/// strictly so a misparse can never shift paths onto the wrong record.
fn parse_raw_z(raw: &str) -> Result<Vec<Change>> {
    let mut out = Vec::new();
    if raw.is_empty() {
        return Ok(out);
    }
    let body = raw
        .strip_suffix('\0')
        .ok_or_else(|| malformed("missing NUL terminator"))?;
    let mut tokens = body.split('\0');
    while let Some(token) = tokens.next() {
        let header = token
            .strip_prefix(':')
            .ok_or_else(|| malformed("record header lacks ':' prefix"))?;
        let path = tokens
            .next()
            .ok_or_else(|| malformed("record has no path"))?;
        if path.is_empty() {
            return Err(malformed("empty path"));
        }
        let f: Vec<&str> = header.split(' ').collect();
        let [old_mode, new_mode, old_oid, new_oid, st] = f[..] else {
            return Err(malformed(&format!("expected 5 header fields: {header}")));
        };
        if !valid_mode(old_mode) || !valid_mode(new_mode) {
            return Err(malformed(&format!("bad mode: {header}")));
        }
        if !valid_oid(old_oid) || !valid_oid(new_oid) || old_oid.len() != new_oid.len() {
            return Err(malformed(&format!("bad object id: {header}")));
        }
        // Score suffixes (R100, C075) only appear with -M/-C, which we never pass.
        let status = match st {
            "A" => Status::Added,
            "D" => Status::Deleted,
            "M" => Status::Modified,
            "T" => Status::TypeChanged,
            _ => return Err(Error::Operational(format!("unsupported diff status: {st}"))),
        };
        out.push(Change {
            status,
            path: path.to_string(),
            old_mode: old_mode.into(),
            new_mode: new_mode.into(),
            old_oid: old_oid.into(),
            new_oid: new_oid.into(),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const Z: &str = "0000000000000000000000000000000000000000";
    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn parses_raw_z_output() {
        let raw = format!(
            ":100644 100644 {A} {B} M\0src/a.rs\0:000000 100644 {Z} {B} A\0new file.txt\0:100644 000000 {A} {Z} D\0gone.txt\0:100644 120000 {A} {B} T\0link\0:100644 100755 {A} {A} M\0line\nbreak\0"
        );
        let c = parse_raw_z(&raw).unwrap();
        assert_eq!(c.len(), 5);
        assert_eq!(c[0].status, Status::Modified);
        assert_eq!(c[0].new_oid, B);
        assert_eq!(c[1].path, "new file.txt");
        assert_eq!(c[3].status, Status::TypeChanged);
        assert_eq!(c[4].path, "line\nbreak");
        assert_eq!(c[4].new_mode, "100755");
        assert_eq!(
            counts(&c),
            Counts {
                added: 1,
                modified: 3,
                deleted: 1
            }
        );
    }

    #[test]
    fn rejects_bad_framing() {
        let ok = format!(":100644 100644 {A} {B} M\0a\0");
        assert!(parse_raw_z(&ok).is_ok());
        let bad = [
            format!("100644 100644 {A} {B} M\0a\0"),
            format!(":100644 100644 {A} {B} M\0a"),
            format!(":100644 100644 {A} {B} M\0\0"),
            format!(":100644 100644 {A} {B} M\0"),
            format!(":100644 100644 {A} {B} M x\0a\0"),
            format!(":100644 100644 {A} {B}\0a\0"),
            format!(":100644  100644 {A} {B} M\0a\0"),
            format!(":100644 100644 {A} {B} M100\0a\0"),
            format!(":100644 100644 {A} {B} R100\0a\0b\0"),
            format!(":100644 100644 abc {B} M\0a\0"),
            format!(":10064x 100644 {A} {B} M\0a\0"),
            format!("\0:100644 100644 {A} {B} M\0a\0"),
        ];
        for raw in &bad {
            assert!(
                matches!(parse_raw_z(raw), Err(Error::Operational(_))),
                "accepted {raw:?}"
            );
        }
    }

    #[test]
    fn empty_output_is_no_changes() {
        assert!(parse_raw_z("").unwrap().is_empty());
    }
}
