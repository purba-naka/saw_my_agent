//! The outline printed by `activity --attention`.

use super::{Attention, Finding, Level};
use crate::activity::Session;
use crate::insights::{evidence_line, one_line};
use crate::style::{self, paint};

/// Evidence lines shown under one finding; `Attention` has all of them.
const EVIDENCE: usize = 5;

/// `2 to check now, 1 note`, or that nothing was found.
pub fn summary(found: &Attention) -> String {
    let check = found
        .findings
        .iter()
        .filter(|f| f.level == Level::Check)
        .count();
    match (check, found.findings.len() - check) {
        (0, 0) if found.not_checked.len() > 1 => "nothing found in what could be checked".into(),
        (0, 0) => "nothing found".into(),
        (0, notes) => format!("{notes} to know"),
        (check, 0) => format!("{check} to check now"),
        (check, notes) => format!("{check} to check now, {notes} to know"),
    }
}

/// `session` must be the one `found` was computed from.
pub fn render_text(found: &Attention, session: &Session, colour: bool) -> String {
    let mut out = format!(
        "  {}: {}\n",
        paint(colour, style::BOLD, "Attention"),
        summary(found)
    );
    for finding in &found.findings {
        push_finding(&mut out, finding, session, colour);
    }
    out.push_str(&format!(
        "    {}\n",
        paint(colour, style::BOLD, "Not checked")
    ));
    for note in &found.not_checked {
        let note = one_line(note);
        out.push_str(&format!("      {}\n", paint(colour, style::DIM, &note)));
    }
    out
}

fn push_finding(out: &mut String, finding: &Finding, session: &Session, colour: bool) {
    let mark = match finding.level {
        Level::Check => paint(colour, style::RED, "!"),
        Level::Note => paint(colour, style::YELLOW, "·"),
    };
    out.push_str(&format!("    {mark} {}\n", finding.text));
    let calls = finding.calls.iter().take(EVIDENCE);
    for e in calls.filter_map(|&i| session.entries.get(i)) {
        out.push_str(&evidence_line(e, colour));
    }
    let more = finding.calls.len().saturating_sub(EVIDENCE);
    if more > 0 {
        out.push_str(&format!("          … and {more} more\n"));
    }
    if !finding.paths.is_empty() {
        let paths = super::findings::listed(&finding.paths);
        out.push_str(&format!("          in {paths}\n"));
    }
    out.push_str(&format!(
        "          {}\n",
        paint(colour, style::DIM, finding.advice)
    ));
}
