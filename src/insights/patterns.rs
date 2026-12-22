//! Repeated calls, failure streaks and files read many times.

use std::cmp::Reverse;
use std::collections::HashMap;

use super::files::FileIndex;
use super::{Observation, ObservationKind, one_line};
use crate::activity::{Entry, canonical};

const REPEATS: usize = 3;
const STREAK: usize = 3;
const REREADS: usize = 5;

/// The same tool with exactly the same input. A missing or truncated input is
/// never treated as identical: what differed may be what was not kept.
pub(super) fn repeated(entries: &[Entry]) -> Vec<Observation> {
    let mut groups: HashMap<(&str, String), Vec<usize>> = HashMap::new();
    for (i, e) in entries.iter().enumerate() {
        if !e.input.is_null() && e.input.get("_truncated").is_none() {
            // The JSON text is a hashable stand-in for the value.
            let key = (e.tool.as_str(), e.input.to_string());
            groups.entry(key).or_default().push(i);
        }
    }
    let mut found: Vec<_> = groups
        .into_iter()
        .filter(|(_, calls)| calls.len() >= REPEATS)
        .collect();
    // HashMap order is random; order by first call.
    found.sort_by_key(|(_, calls)| calls[0]);
    found
        .into_iter()
        .map(|((tool, _), calls)| Observation {
            kind: ObservationKind::Repeated,
            text: format!(
                "{} ran {} times with the same input",
                one_line(tool),
                calls.len()
            ),
            calls,
            paths: Vec::new(),
        })
        .collect()
}

/// Consecutive failures of one tool by one agent. Calls of other agents in
/// between do not matter; any other call by the same agent (another tool, a
/// success or an unknown outcome) ends the streak.
pub(super) fn failure_streaks(entries: &[Entry]) -> Vec<Observation> {
    // Race streams name a subagent by its parent call, hooks by `agent_id`.
    let mut runs: HashMap<(Option<&str>, Option<&str>), Vec<usize>> = HashMap::new();
    let mut found: Vec<Vec<usize>> = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        let agent = (e.agent_id.as_deref(), e.parent_call.as_deref());
        let run = runs.entry(agent).or_default();
        // A call the user stopped did not fail on its own.
        let failed = e.ok == Some(false) && e.state.as_deref() != Some("interrupted");
        let continues = failed && run.first().is_none_or(|&f| entries[f].tool == e.tool);
        if !continues {
            // `take` empties the run and hands over what it held.
            let ended = std::mem::take(run);
            if ended.len() >= STREAK {
                found.push(ended);
            }
        }
        if failed {
            run.push(i);
        }
    }
    found.extend(runs.into_values().filter(|run| run.len() >= STREAK));
    found.sort_by_key(|calls| calls[0]);
    found
        .into_iter()
        .map(|calls| {
            let first = &entries[calls[0]];
            let who = if first.agent_id.is_some() || first.parent_call.is_some() {
                " (subagent)"
            } else {
                ""
            };
            Observation {
                kind: ObservationKind::FailureStreak,
                text: format!(
                    "{} failed {} times in a row{who}",
                    one_line(&first.tool),
                    calls.len()
                ),
                calls,
                paths: Vec::new(),
            }
        })
        .collect()
}

/// Files one agent read many times over with the same `offset` and `limit`.
/// Paging through a large file, or one read per subagent, is not repetition.
pub(super) fn rereads(entries: &[Entry], index: &FileIndex) -> Vec<Observation> {
    let mut found = Vec::new();
    for file in index.files() {
        let mut ranges: HashMap<_, Vec<usize>> = HashMap::new();
        for &i in &file.read_calls {
            let e = &entries[i];
            // A batch has no range of its own to compare.
            if canonical(&e.tool) != "Read" {
                continue;
            }
            let range = format!("{} {}", e.input["offset"], e.input["limit"]);
            ranges
                .entry((&e.agent_id, &e.parent_call, range))
                .or_default()
                .push(i);
        }
        // HashMap order is random: take the largest group, earliest first.
        let most = ranges
            .into_values()
            .max_by_key(|calls| (calls.len(), Reverse(calls[0])));
        if let Some(calls) = most.filter(|calls| calls.len() >= REREADS) {
            found.push(Observation {
                kind: ObservationKind::Reread,
                text: format!(
                    "Read was called {} times with the same range on {}",
                    calls.len(),
                    one_line(&file.path)
                ),
                calls,
                paths: vec![file.path.clone()],
            });
        }
    }
    found
}
