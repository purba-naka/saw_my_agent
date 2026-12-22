//! Terminal and plain-text rendering of a run.

use super::{MS_PER_SEC, Run};

impl Run {
    pub fn display(&self) {
        use crate::style::{self, Stream};
        if style::on(Stream::Out) {
            print!("{}", self.pretty());
            return;
        }
        println!("Run {}  base {}", self.id, self.base);
        for (i, a) in self.attempts.iter().enumerate() {
            let cost = a
                .metrics
                .cost_usd
                .map_or("unknown".into(), |v| format!("${v:.6}"));
            let token = |x: Option<u64>| x.map_or("?".into(), |v| v.to_string());
            let m = &a.metrics;
            let mut extra = match (m.cache_read_tokens, m.cache_creation_tokens) {
                (None, None) => String::new(),
                (r, c) => format!(" (+{} cached)", r.unwrap_or(0) + c.unwrap_or(0)),
            };
            if let Some(d) = m.permission_denials.filter(|&d| d > 0) {
                extra.push_str(&format!("  denied={d}"));
            }
            if let Some(s) = m.subagents.filter(|&s| s > 0) {
                extra.push_str(&format!("  subagents={s}"));
            }
            println!(
                "{}/{}  {}  {}  check={}  {} files  tokens={}/{}{}  cost={}  {}ms",
                self.id,
                i + 1,
                a.agent,
                a.status,
                match a.check {
                    Some(true) => "PASS",
                    Some(false) => "FAIL",
                    None => "-",
                },
                a.files.map_or("?".into(), |v| v.to_string()),
                token(m.input_tokens),
                token(m.output_tokens),
                extra,
                cost,
                a.duration_ms
            );
        }
    }
}
impl Run {
    /// Table for terminals. Unknown values stay `?`/`unknown`, never 0.
    pub(super) fn pretty(&self) -> String {
        use crate::style::{self, Cell};
        let q = |x: Option<u64>| x.map_or("?".to_string(), |v| v.to_string());
        let rows: Vec<Vec<Cell>> = self
            .attempts
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let m = &a.metrics;
                let status_color = match a.status.as_str() {
                    "completed" => style::GREEN,
                    "check_failed" | "failed" | "setup_failed" => style::RED,
                    _ => style::YELLOW,
                };
                let check = match a.check {
                    Some(true) => Cell::colored("PASS", style::GREEN),
                    Some(false) => Cell::colored("FAIL", style::RED),
                    None => Cell::plain("-"),
                };
                let mut notes = Vec::new();
                if m.cache_read_tokens.is_some() || m.cache_creation_tokens.is_some() {
                    let c = m.cache_read_tokens.unwrap_or(0) + m.cache_creation_tokens.unwrap_or(0);
                    notes.push(format!("+{c} cached"));
                }
                if let Some(d) = m.permission_denials.filter(|&d| d > 0) {
                    notes.push(format!("denied={d}"));
                }
                if let Some(s) = m.subagents.filter(|&s| s > 0) {
                    notes.push(format!("subagents={s}"));
                }
                vec![
                    Cell::plain((i + 1).to_string()),
                    Cell::plain(&a.agent),
                    Cell::colored(&a.status, status_color),
                    check,
                    Cell::plain(a.files.map_or("?".into(), |v| v.to_string())),
                    Cell::plain(format!("{}/{}", q(m.input_tokens), q(m.output_tokens))),
                    Cell::plain(m.cost_usd.map_or("unknown".into(), |v| format!("${v:.4}"))),
                    Cell::plain(format!("{:.1}s", a.duration_ms as f64 / MS_PER_SEC as f64)),
                    Cell::plain(notes.join("  ")),
                ]
            })
            .collect();
        format!(
            "{} {}  base {}\n{}",
            style::paint(true, style::BOLD, "Run"),
            self.id,
            style::paint(true, style::DIM, &self.base),
            style::table(
                true,
                &[
                    "#",
                    "AGENT",
                    "STATUS",
                    "CHECK",
                    "FILES",
                    "TOKENS in/out",
                    "COST",
                    "TIME",
                    "NOTES"
                ],
                &rows
            )
        )
    }
}
