use crate::{Error, Result, process::Outcome, runner::Metrics};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

mod adoption;
mod attempts;
mod cleanup;
mod display;
mod record;

pub use adoption::adopt;
pub use attempts::execute;
pub use cleanup::{RunCleanItem, RunCleanReport, clean};
pub use record::{RunSummary, attempt_trees, list, load};

// The tests below sit directly in this module and reach these by name.
#[cfg(test)]
use crate::store::Repo;
#[cfg(test)]
use attempts::denial_warning;
#[cfg(test)]
use std::{env, time::Duration};

#[derive(Serialize, Deserialize)]
pub struct Run {
    schema_version: u32,
    id: String,
    base: String,
    attempts: Vec<Attempt>,
}
#[derive(Serialize, Deserialize)]
struct Attempt {
    agent: String,
    status: String,
    check: Option<bool>,
    files: Option<usize>,
    #[serde(default)]
    baseline: Option<String>,
    result: Option<String>,
    duration_ms: u64,
    metrics: Metrics,
}
pub(crate) fn valid_run_id(id: &str) -> bool {
    id.strip_prefix('r')
        .is_some_and(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
}
/// Picks the numerically newest valid run id. Foreign names are skipped so a
/// stray directory cannot shadow real runs; ordering by (digit count, digits)
/// is numeric without overflow risk, so `r10` beats `r9`.
fn latest_run_id(names: impl IntoIterator<Item = String>) -> Option<String> {
    names
        .into_iter()
        .filter(|n| valid_run_id(n))
        .max_by(|a, b| {
            let key = |s: &String| {
                let d = s[1..].trim_start_matches('0').to_owned();
                (d.len(), d)
            };
            key(a).cmp(&key(b)).then_with(|| a.cmp(b))
        })
}

/// Run ids are `r<nanos since epoch>`; this recovers an approximate
/// creation time for listing and retention without a separate field.
fn created_at_ms(id: &str) -> Option<u64> {
    id.strip_prefix('r')?
        .parse::<u128>()
        .ok()
        .map(|n| (n / NANOS_PER_MS) as u64)
}

const SCHEMA_VERSION: u32 = 1;
const SHA1_HEX_LEN: usize = 40;
const SHA256_HEX_LEN: usize = 64;
const MS_PER_SEC: u64 = 1000;
const NANOS_PER_MS: u128 = 1_000_000;

/// Largest `run.json` read; real records are a few KiB.
const MAX_RUN_RECORD: u64 = 1024 * 1024;

impl Run {
    fn valid_for(&self, id: &str) -> bool {
        self.schema_version == SCHEMA_VERSION
            && self.id == id
            && matches!(self.base.len(), SHA1_HEX_LEN | SHA256_HEX_LEN)
            && self.base.bytes().all(|b| b.is_ascii_hexdigit())
    }

    fn save(&self, dir: &Path) -> Result<()> {
        let tmp = dir.join("run.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?).map_err(io)?;
        fs::rename(tmp, dir.join("run.json")).map_err(io)
    }

    pub fn exit_code(&self) -> i32 {
        if crate::process::cancelled() || self.attempts.iter().any(|a| a.status == "interrupted") {
            Outcome::Cancelled.code()
        } else if self.attempts.iter().any(|a| a.status == "timed_out") {
            Outcome::TimedOut.code()
        } else {
            i32::from(self.failed())
        }
    }
    pub fn failed(&self) -> bool {
        self.attempts.iter().any(|a| a.status != "completed")
    }
}

fn io(e: std::io::Error) -> Error {
    Error::io("race storage", e)
}

fn baseline_ref(id: &str, n: usize) -> String {
    format!("refs/saw/runs/{id}/baselines/{n}")
}

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
pub(crate) mod common;

/// Regression: a Ctrl-C seen by the caller's scope before the race starts
/// must stop it; the race used to create a fresh token and lose the signal.
#[cfg(test)]
#[test]
fn race_honours_cancellation_from_enclosing_scope() {
    let t = common::TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let run = crate::process::with_cancellation(crate::process::already_cancelled(), || {
        execute(
            &repo,
            &["mock:pass".into(), "mock:pass".into()],
            "p",
            Some("sleep 30"),
            None,
            None,
            None,
        )
    })
    .unwrap();
    assert!(run.attempts.iter().all(|a| a.status == "interrupted"));
    assert!(run.attempts.iter().all(|a| a.result.is_none()));
    for n in 1..=2 {
        let wt = env::temp_dir().join(format!("saw-{}-{n}", run.id));
        assert!(!wt.exists(), "worktree created after cancellation");
    }
}

#[cfg(test)]
#[test]
fn adopt_requires_matching_baseline_evidence() {
    let t = common::TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    t.write("a", "dirty");
    let repo = Repo::open(t.path()).unwrap();
    let mut run = execute(
        &repo,
        &["mock:pass".into(), "mock:pass".into()],
        "test",
        None,
        None,
        None,
        None,
    )
    .unwrap();
    crate::workspace::clean(&repo, Duration::ZERO, true).unwrap();
    let target = format!("{}/1", run.id);
    let record = repo.saw_dir().join("runs").join(&run.id).join("run.json");
    let original = fs::read(&record).unwrap();
    let wrong = t.git(&["rev-parse", "HEAD^{tree}"]).trim().to_owned();
    assert_ne!(run.attempts[0].baseline.as_ref().unwrap(), &wrong);
    run.attempts[0].baseline = Some(wrong);
    fs::write(&record, serde_json::to_vec(&run).unwrap()).unwrap();
    assert!(adopt(&repo, &target, Some("wrong")).is_err());
    run.attempts[0].baseline = run.attempts[1].baseline.clone();
    run.base = run.attempts[0].result.clone().unwrap();
    fs::write(&record, serde_json::to_vec(&run).unwrap()).unwrap();
    assert!(adopt(&repo, &target, Some("wrong-base")).is_err());
    fs::write(&record, original).unwrap();
    let reference = format!("refs/saw/runs/{}/baselines/1", run.id);
    t.git(&["update-ref", "-d", &reference]);
    assert!(adopt(&repo, &target, Some("legacy")).is_err());
    assert!(
        t.git(&["branch", "--list", "wrong", "wrong-base", "legacy"])
            .is_empty()
    );
    adopt(&repo, &format!("{}/2", run.id), Some("winner")).unwrap();
    assert_eq!(t.git(&["show", "winner:a"]), "base");
    clean(&repo, Duration::ZERO, true).unwrap();
    assert!(t.git(&["for-each-ref", "refs/saw/runs"]).is_empty());
}

#[cfg(test)]
#[test]
fn partial_run_clean_failure_keeps_evidence() {
    let t = common::TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let agents = ["mock:pass".to_string(), "mock:pass".to_string()];
    let first = execute(&repo, &agents, "", None, None, None, None).unwrap();
    let second = execute(&repo, &agents, "", None, None, None, None).unwrap();
    assert_ne!(first.id, second.id);
    crate::workspace::clean(&repo, Duration::ZERO, true).unwrap();
    crate::workspace::arm_failpoint("run-remove");
    let report = clean(&repo, Duration::ZERO, true).unwrap();
    assert_eq!(report.items.len(), 2);
    let failed: Vec<_> = report.items.iter().filter(|i| i.error.is_some()).collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(report.items.iter().filter(|i| i.removed).count(), 1);
    let id = &failed[0].id;
    assert!(
        repo.saw_dir()
            .join("runs")
            .join(id)
            .join("run.json")
            .exists()
    );
    assert!(
        !t.git(&["for-each-ref", &format!("refs/saw/runs/{id}/")])
            .is_empty()
    );
    let code = crate::commands::clean_exit(
        report.applied,
        report
            .items
            .iter()
            .map(|i| (i.error.is_some(), i.eligible, i.removed)),
    );
    assert_eq!(code, 1);
    assert!(load(&repo, Some(id)).is_ok());
}

#[cfg(test)]
#[test]
fn latest_run_skips_foreign_and_orders_numerically() {
    let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        latest_run_id(ids(&["r9", "r10", "r2"])).as_deref(),
        Some("r10")
    );
    assert_eq!(
        latest_run_id(ids(&["r1", "zzz", "rx", "r"])).as_deref(),
        Some("r1")
    );
    assert_eq!(latest_run_id(ids(&["foreign"])), None);
    let t = common::TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let foreign = repo.saw_dir().join("runs").join("zzz");
    fs::create_dir_all(&foreign).unwrap();
    fs::write(foreign.join("run.json"), "{}").unwrap();
    assert!(matches!(load(&repo, None), Err(Error::Usage(m)) if m == "No runs"));
}

#[cfg(test)]
#[test]
fn interrupted_and_invalid_records() {
    let t = common::TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let root = repo.saw_dir().join("runs");
    fs::create_dir_all(root.join("r1")).unwrap();
    assert!(!list(&repo).unwrap()[0].readable);
    let lock = t.path().join(".git/refs/saw/runs");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    fs::write(&lock, "blocked").unwrap();
    assert!(
        execute(
            &repo,
            &["mock:pass".into(), "mock:pass".into()],
            "",
            None,
            None,
            None,
            None
        )
        .is_err()
    );
    fs::remove_file(lock).unwrap();
    let mut run = load(&repo, None).unwrap();
    assert_eq!(run.exit_code(), 130);
    assert!(run.attempts.iter().all(|a| a.files.is_none()));
    let dir = root.join(&run.id);
    run.attempts[0].files = Some(0);
    run.save(&dir).unwrap();
    assert_eq!(load(&repo, None).unwrap().attempts[0].files, Some(0));
    run.base.replace_range(6..8, "é");
    run.save(&dir).unwrap();
    assert!(load(&repo, None).is_err());
    assert!(list(&repo).unwrap().iter().all(|s| !s.readable));
    assert!(
        clean(&repo, Duration::ZERO, true)
            .unwrap()
            .items
            .iter()
            .all(|i| !i.eligible)
    );
}

#[cfg(test)]
#[test]
fn failed_setup_and_resumable_cleanup() {
    let t = common::TempRepo::new();
    t.write("a", "base");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let run = execute(
        &repo,
        &["mock:pass".into(), "mock:pass".into()],
        "",
        Some("echo changed > a && exit 1"),
        None,
        None,
        None,
    )
    .unwrap();
    crate::workspace::clean(&repo, Duration::ZERO, true).unwrap();
    assert!(
        run.attempts
            .iter()
            .all(|a| a.status == "setup_failed" && a.files.is_none())
    );
    let prefix = format!("refs/saw/runs/{}", run.id);
    t.git(&["update-ref", &format!("{prefix}/1"), &run.base]);
    let lock = t.path().join(".git").join(&prefix).join("base.lock");
    fs::write(&lock, "").unwrap();
    let report = clean(&repo, Duration::ZERO, true).unwrap();
    assert!(report.items[0].error.is_some());
    assert_eq!(t.git(&["for-each-ref", &prefix]).lines().count(), 2);
    assert!(!list(&repo).unwrap()[0].readable);
    fs::remove_file(lock).unwrap();
    assert!(clean(&repo, Duration::ZERO, true).unwrap().items[0].removed);
    assert!(t.git(&["for-each-ref", &prefix]).is_empty());
    assert!(list(&repo).unwrap().is_empty());
}

#[cfg(test)]
#[test]
fn denial_warning_never_suggests_the_mode_already_in_use() {
    let none = denial_warning(1, 2, None);
    assert!(none.contains("--permission-mode acceptEdits"), "{none}");
    let accept = denial_warning(1, 2, Some("acceptEdits"));
    assert!(
        !accept.contains("pass --permission-mode acceptEdits"),
        "{accept}"
    );
    assert!(accept.contains("still refused"), "{accept}");
    assert!(accept.contains("outside the worktree"), "{accept}");
}

#[cfg(test)]
#[test]
fn pretty_table_keeps_unknowns_and_colours_status() {
    let t = common::TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let run = execute(
        &repo,
        &["mock:pass".into(), "mock:fail".into()],
        "p",
        None,
        None,
        None,
        None,
    )
    .unwrap();
    let out = run.pretty();
    println!("{out}");
    assert!(out.contains("[32mcompleted"), "{out:?}");
    assert!(out.contains("[31mfailed"), "{out:?}");
    assert!(out.contains("TOKENS in/out") && out.contains("mock:fail"));
    assert!(out.contains("unknown"), "mock cost is unknown, not 0");
}

#[cfg(test)]
#[test]
fn oversized_or_linked_run_records_are_rejected() {
    let t = common::TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let run = execute(
        &repo,
        &["mock:pass".into(), "mock:pass".into()],
        "p",
        None,
        None,
        None,
        None,
    )
    .unwrap();
    let record = repo.saw_dir().join("runs").join(&run.id).join("run.json");
    let mut data = fs::read(&record).unwrap();
    // Still valid JSON (trailing whitespace), but over the cap.
    data.resize(MAX_RUN_RECORD as usize + 1, b' ');
    fs::write(&record, &data).unwrap();
    let err = load(&repo, Some(&run.id)).err().unwrap();
    assert!(err.to_string().contains("1 MiB"), "{err}");
    assert!(!list(&repo).unwrap()[0].readable);
    fs::remove_file(&record).unwrap();
    fs::create_dir(&record).unwrap();
    assert!(
        load(&repo, Some(&run.id)).is_err(),
        "a directory is not a record"
    );
}

#[cfg(test)]
#[test]
fn attempt_trees_tells_missing_evidence_from_git_errors() {
    let t = common::TempRepo::new();
    t.write("a", "1");
    t.commit_all("base");
    let repo = Repo::open(t.path()).unwrap();
    let run = execute(
        &repo,
        &["mock:pass".into(), "mock:pass".into()],
        "p",
        None,
        None,
        None,
        None,
    )
    .unwrap();
    assert!(attempt_trees(&repo, &run.id, 1).is_ok());
    t.git(&["update-ref", "-d", &baseline_ref(&run.id, 1)]);
    let missing = attempt_trees(&repo, &run.id, 1).err().unwrap().to_string();
    assert!(
        missing.contains("missing") && !missing.contains("does not match"),
        "{missing}"
    );
}
