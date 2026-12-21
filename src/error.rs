use std::io;
use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("git is not installed or not on PATH")]
    GitMissing,
    #[error("not inside a git repository: {0}")]
    NotARepo(PathBuf),
    #[error("git {args} failed (exit {code}): {stderr}")]
    Git {
        args: String,
        code: i32,
        stderr: String,
    },
    #[error("snapshot not found: {0}")]
    SnapshotNotFound(String),
    #[error("ambiguous snapshot id '{0}', matches: {1}")]
    AmbiguousSnapshot(String, String),
    #[error("another saw-my-agent command holds the lock at {0}")]
    LockHeld(PathBuf),
    #[error("refusing unsafe path from snapshot: {0}")]
    UnsafePath(String),
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Operational(String),
    #[error("guard {stage} failed ({context}): {source}")]
    Guard {
        stage: &'static str,
        context: String,
        #[source]
        source: Box<Error>,
    },
}

impl Error {
    pub fn io(context: impl Into<String>, source: io::Error) -> Self {
        Error::Io {
            context: context.into(),
            source,
        }
    }

    /// Exhaustive on purpose: adding a variant must force an exit-code decision.
    pub fn exit_code(&self) -> i32 {
        match self {
            Error::GitMissing | Error::NotARepo(_) | Error::Usage(_) => 2,
            Error::LockHeld(_) => 3,
            Error::Guard { .. } => 70,
            Error::Git { .. }
            | Error::SnapshotNotFound(_)
            | Error::AmbiguousSnapshot(..)
            | Error::UnsafePath(_)
            | Error::Io { .. }
            | Error::Json(_)
            | Error::Operational(_) => 1,
        }
    }
}

/// Maximum bytes of external diagnostic text (e.g. git stderr) kept in errors.
pub const MAX_DIAGNOSTIC_BYTES: usize = 4 * 1024;

/// Invisible characters that change how surrounding text is displayed or
/// hide it: bidirectional overrides and isolates (which can make a command
/// read differently than it runs), zero-width characters and the BOM.
fn is_invisible_format(c: char) -> bool {
    matches!(c,
        '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{2069}'
        | '\u{feff}')
}

/// Makes untrusted text safe to print to a terminal: control characters other
/// than `\n` and `\t` (ESC, CR, BEL, C1 controls...) and invisible formatting
/// characters become `\u{..}` escapes so escape sequences cannot be injected
/// and text cannot be visually reordered or hidden. Output is capped at `max`
/// bytes.
pub fn sanitize_diagnostic(text: &str, max: usize) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if out.len() >= max {
            out.push_str("... [truncated]");
            break;
        }
        if (c.is_control() && c != '\n' && c != '\t') || is_invisible_format(c) {
            out.push_str(&c.escape_unicode().to_string());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_code_mapping_covers_every_variant() {
        let io_err = || io::Error::other("x");
        let json = serde_json::from_str::<u8>("x").unwrap_err();
        let cases = [
            (Error::Usage("u".into()), 2),
            (Error::GitMissing, 2),
            (Error::NotARepo(PathBuf::from("p")), 2),
            (Error::LockHeld(PathBuf::from("l")), 3),
            (
                Error::Guard {
                    stage: "s",
                    context: "c".into(),
                    source: Box::new(Error::Operational("o".into())),
                },
                70,
            ),
            (Error::Operational("o".into()), 1),
            (Error::io("ctx", io_err()), 1),
            (Error::Json(json), 1),
            (
                Error::Git {
                    args: "a".into(),
                    code: 128,
                    stderr: "e".into(),
                },
                1,
            ),
            (Error::SnapshotNotFound("s".into()), 1),
            (Error::AmbiguousSnapshot("a".into(), "b".into()), 1),
            (Error::UnsafePath("p".into()), 1),
        ];
        for (error, code) in cases {
            assert_eq!(error.exit_code(), code, "{error:?}");
        }
    }

    #[test]
    fn sanitize_escapes_controls_and_caps_length() {
        let s = sanitize_diagnostic("MARKER\x1b[31mred\x07\r\u{9b}ok\n\tline", 100);
        assert!(s.contains("MARKER"));
        assert!(s.contains("\n\tline"));
        assert!(!s.chars().any(|c| c.is_control() && c != '\n' && c != '\t'));
        assert!(s.contains("\\u{1b}[31mred"));
        let spoof = sanitize_diagnostic("rm \u{202e}txt.exe a\u{200b}b \u{2066}c\u{feff}", 100);
        for esc in ["\\u{202e}", "\\u{200b}", "\\u{2066}", "\\u{feff}"] {
            assert!(spoof.contains(esc), "{esc} not escaped in {spoof:?}");
        }
        assert!(!spoof.chars().any(is_invisible_format), "{spoof:?}");
        let plain = "caf\u{e9} \u{4e2d}\u{6587} \u{1f600}";
        assert_eq!(
            sanitize_diagnostic(plain, 100),
            plain,
            "ordinary text is unchanged"
        );
        let long = sanitize_diagnostic(&"é".repeat(10_000), MAX_DIAGNOSTIC_BYTES);
        assert!(long.len() <= MAX_DIAGNOSTIC_BYTES + 32);
        assert!(long.ends_with("[truncated]"));
    }
}
