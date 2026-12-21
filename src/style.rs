//! Terminal styling. Colour and tables appear only when the stream is an
//! interactive terminal; piped output stays plain so scripts and tests see a
//! stable format. `NO_COLOR` (any value) and `TERM=dumb` turn styling off.

use std::io::IsTerminal;
use std::sync::OnceLock;

#[derive(Clone, Copy)]
pub enum Stream {
    Out,
    Err,
}

pub const BOLD: &str = "1";
pub const DIM: &str = "2";
pub const RED: &str = "31";
pub const GREEN: &str = "32";
pub const YELLOW: &str = "33";
pub const CYAN: &str = "36";

/// Whether styled output should be used on this stream.
pub fn on(stream: Stream) -> bool {
    static OUT: OnceLock<bool> = OnceLock::new();
    static ERR: OnceLock<bool> = OnceLock::new();
    match stream {
        Stream::Out => *OUT.get_or_init(|| detect(std::io::stdout().is_terminal())),
        Stream::Err => *ERR.get_or_init(|| detect(std::io::stderr().is_terminal())),
    }
}

fn detect(is_terminal: bool) -> bool {
    is_terminal
        && std::env::var_os("NO_COLOR").is_none()
        && std::env::var("TERM").map_or(true, |t| t != "dumb")
        && enable_virtual_terminal()
}

/// Old Windows consoles print escape codes literally unless this is enabled.
/// Failure means "no colour", never an error.
#[cfg(windows)]
fn enable_virtual_terminal() -> bool {
    use windows_sys::Win32::System::Console::{
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE,
        STD_OUTPUT_HANDLE, SetConsoleMode,
    };
    [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
        .into_iter()
        .all(|id| unsafe {
            let handle = GetStdHandle(id);
            let mut mode = 0;
            // Redirected streams are not consoles; leave them alone.
            GetConsoleMode(handle, &mut mode) == 0
                || SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
        })
}

#[cfg(not(windows))]
fn enable_virtual_terminal() -> bool {
    true
}

pub fn paint(on: bool, code: &str, text: &str) -> String {
    if on {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

/// Colour for a change letter (A added, M modified, D deleted, T type change).
pub fn change_color(letter: char) -> &'static str {
    match letter {
        'A' => GREEN,
        'D' => RED,
        _ => YELLOW,
    }
}

pub struct Cell {
    pub text: String,
    pub color: Option<&'static str>,
}

impl Cell {
    pub fn plain(text: impl Into<String>) -> Cell {
        Cell {
            text: text.into(),
            color: None,
        }
    }
    pub fn colored(text: impl Into<String>, color: &'static str) -> Cell {
        Cell {
            text: text.into(),
            color: Some(color),
        }
    }
}

/// Aligned columns with a bold header and a dim rule. Widths use character
/// counts of the plain text, so escape codes never disturb alignment. The
/// last column is not padded.
pub fn table(on: bool, headers: &[&str], rows: &[Vec<Cell>]) -> String {
    let cols = headers.len();
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.text.chars().count());
        }
    }
    let line = |cells: Vec<(String, Option<&str>)>| {
        let mut out = String::new();
        for (i, (text, color)) in cells.into_iter().enumerate() {
            let pad = if i + 1 < cols {
                widths[i] - text.chars().count()
            } else {
                0
            };
            let shown = color.map_or(text.clone(), |c| paint(on, c, &text));
            out.push_str(&shown);
            out.push_str(&" ".repeat(pad));
            if i + 1 < cols {
                out.push_str("  ");
            }
        }
        out.push('\n');
        out
    };
    let mut out = line(
        headers
            .iter()
            .map(|h| (h.to_string(), Some(BOLD)))
            .collect(),
    );
    let rule: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
    out.push_str(&line(rule.into_iter().map(|r| (r, Some(DIM))).collect()));
    for row in rows {
        out.push_str(&line(
            row.iter().map(|c| (c.text.clone(), c.color)).collect(),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_when_off_and_aligned_by_visible_width() {
        let rows = vec![
            vec![Cell::colored("ok", GREEN), Cell::plain("git version")],
            vec![Cell::colored("FAIL", RED), Cell::plain("é")],
        ];
        let plain = table(false, &["CHECK", "DETAIL"], &rows);
        assert!(!plain.contains('\x1b'));
        let lines: Vec<&str> = plain.lines().collect();
        assert_eq!(lines[0], "CHECK  DETAIL");
        assert_eq!(lines[2], "ok     git version");
        assert_eq!(lines[3], "FAIL   é");

        let styled = table(true, &["CHECK", "DETAIL"], &rows);
        assert!(styled.contains("\x1b[32mok\x1b[0m"));
        let visible: String = strip(&styled);
        assert_eq!(visible, plain, "escape codes must not change layout");
    }

    fn strip(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                for n in chars.by_ref() {
                    if n == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn change_letters_have_distinct_colours() {
        assert_eq!(change_color('A'), GREEN);
        assert_eq!(change_color('D'), RED);
        assert_eq!(change_color('M'), YELLOW);
    }
}
