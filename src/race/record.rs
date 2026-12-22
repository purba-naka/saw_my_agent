//! Reading run records: listing, loading and checking their evidence.

use super::{MAX_RUN_RECORD, Run, baseline_ref, created_at_ms, io, latest_run_id, valid_run_id};
use crate::{Error, Result, store::Repo};
use serde::Serialize;
use std::{fs, path::Path};

#[derive(Serialize)]
pub struct RunSummary {
    pub id: String,
    pub created_at_ms: Option<u64>,
    pub base: String,
    pub attempts: usize,
    pub failed: bool,
    pub readable: bool,
}

/// Lists every run this repository knows about, newest first. Unreadable
/// or corrupt run records are reported as such rather than skipped
/// silently or allowed to abort the whole listing.
pub fn list(repo: &Repo) -> Result<Vec<RunSummary>> {
    let root = repo.saw_dir().join("runs");
    let rd = match fs::read_dir(&root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io(e)),
    };
    let mut out = Vec::new();
    for entry in rd {
        let entry = entry.map_err(io)?;
        let Some(id) = entry.file_name().into_string().ok() else {
            continue;
        };
        if !valid_run_id(&id) {
            continue;
        }
        let path = entry.path().join("run.json");
        if !entry.file_type().map_err(io)?.is_dir() {
            continue;
        }
        let summary = match read_record(&path)
            .ok()
            .and_then(|d| serde_json::from_slice::<Run>(&d).ok())
        {
            Some(run) if run.valid_for(&id) => {
                let attempts = run.attempts.len();
                let failed = run.failed();
                RunSummary {
                    id: id.clone(),
                    created_at_ms: created_at_ms(&id),
                    base: run.base,
                    attempts,
                    failed,
                    readable: true,
                }
            }
            _ => RunSummary {
                id: id.clone(),
                created_at_ms: created_at_ms(&id),
                base: String::new(),
                attempts: 0,
                failed: true,
                readable: false,
            },
        };
        out.push(summary);
    }
    out.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(out)
}

/// Reads a run record: a regular file (no link) of at most 1 MiB.
fn read_record(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let invalid = || Error::Operational("Invalid run record".into());
    let meta = fs::symlink_metadata(path).map_err(io)?;
    if !meta.is_file() || crate::doctor::is_link(&meta) {
        return Err(invalid());
    }
    let file = fs::File::open(path).map_err(io)?;
    if !file.metadata().map_err(io)?.is_file() {
        return Err(invalid());
    }
    let mut data = Vec::new();
    file.take(MAX_RUN_RECORD + 1)
        .read_to_end(&mut data)
        .map_err(io)?;
    if data.len() as u64 > MAX_RUN_RECORD {
        return Err(Error::Operational("Run record exceeds 1 MiB".into()));
    }
    Ok(data)
}

pub fn load(repo: &Repo, id: Option<&str>) -> Result<Run> {
    let root = repo.saw_dir().join("runs");
    let id = match id {
        Some(s) => s.to_owned(),
        None => latest_run_id(
            fs::read_dir(&root)
                .map_err(io)?
                .flatten()
                .filter(|e| e.path().join("run.json").is_file())
                .filter_map(|e| e.file_name().into_string().ok()),
        )
        .ok_or_else(|| Error::Usage("No runs".into()))?,
    };
    if !valid_run_id(&id) {
        return Err(Error::Usage("Invalid run id".into()));
    }
    let run: Run = serde_json::from_slice(&read_record(&root.join(&id).join("run.json"))?)?;
    if !run.valid_for(&id) {
        return Err(Error::Operational("Invalid run record".into()));
    }
    Ok(run)
}
/// Baseline tree and result tree of attempt `n` of run `id`, accepted only
/// when `run.json` agrees with the evidence refs written during the race.
pub fn attempt_trees(repo: &Repo, id: &str, n: usize) -> Result<(String, String)> {
    let run = load(repo, Some(id))?;
    let a = n
        .checked_sub(1)
        .and_then(|i| run.attempts.get(i))
        .ok_or_else(|| Error::Operational("No such attempt".into()))?;
    let (Some(baseline), Some(result)) = (a.baseline.as_deref(), a.result.as_deref()) else {
        return Err(Error::Operational(format!(
            "Attempt {n} has no result ({})",
            a.status
        )));
    };
    // A missing ref is missing evidence; any other Git failure is reported
    // as itself, not disguised as a mismatch.
    let pinned_result = repo.git().ref_target(&format!("refs/saw/runs/{id}/{n}"))?;
    let pinned_baseline = repo.git().ref_target(&baseline_ref(id, n))?;
    let (Some(pinned_result), Some(pinned_baseline)) = (pinned_result, pinned_baseline) else {
        return Err(Error::Operational(format!(
            "Evidence refs for attempt {n} are missing; the run record is not trusted"
        )));
    };
    if pinned_result != result || pinned_baseline != baseline {
        return Err(Error::Operational(
            "Run record does not match its evidence refs".into(),
        ));
    }
    Ok((baseline.to_owned(), repo.git().commit_tree(result)?))
}
