//! Counts and durations per tool and per MCP server.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use super::ToolStat;
use crate::activity::{Entry, mcp_server};

const SLOWEST: usize = 5;

pub(super) fn per_tool(entries: &[Entry]) -> Vec<ToolStat> {
    grouped(entries, |e| Some(&e.tool))
}

pub(super) fn per_server(entries: &[Entry]) -> Vec<ToolStat> {
    grouped(entries, |e| mcp_server(&e.tool))
}

/// Entries for which `name` returns `None` are left out. Most calls first,
/// then by name.
fn grouped(entries: &[Entry], name: impl Fn(&Entry) -> Option<&str>) -> Vec<ToolStat> {
    // A BTreeMap keeps names sorted; the stable sort below preserves that
    // order for equal counts.
    let mut groups: BTreeMap<&str, Vec<&Entry>> = BTreeMap::new();
    for e in entries {
        if let Some(n) = name(e) {
            groups.entry(n).or_default().push(e);
        }
    }
    let mut out: Vec<ToolStat> = groups.into_iter().map(|(n, c)| stat(n, &c)).collect();
    out.sort_by_key(|s| Reverse(s.calls));
    out
}

fn stat(name: &str, calls: &[&Entry]) -> ToolStat {
    let mut known: Vec<u64> = calls.iter().filter_map(|e| e.duration_ms).collect();
    known.sort_unstable();
    let total = known.iter().fold(0u64, |sum, d| sum.saturating_add(*d));
    ToolStat {
        name: name.to_owned(),
        calls: calls.len(),
        failed: calls.iter().filter(|e| e.ok == Some(false)).count(),
        unknown: calls.iter().filter(|e| e.ok.is_none()).count(),
        total_ms: (!known.is_empty()).then_some(total),
        median_ms: median(&known),
    }
}

/// `sorted` must be in ascending order. An even count takes the mean of the two
/// middle values, rounded down.
fn median(sorted: &[u64]) -> Option<u64> {
    let upper = *sorted.get(sorted.len() / 2)?;
    if sorted.len() % 2 == 1 {
        return Some(upper);
    }
    let lower = sorted[sorted.len() / 2 - 1];
    Some(lower + (upper - lower) / 2)
}

/// Indices of the longest calls with a known duration, ties in call order.
pub(super) fn slowest(entries: &[Entry]) -> Vec<usize> {
    let mut timed: Vec<(usize, u64)> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| Some((i, e.duration_ms?)))
        .collect();
    timed.sort_by_key(|&(_, duration)| Reverse(duration));
    timed.into_iter().take(SLOWEST).map(|(i, _)| i).collect()
}
