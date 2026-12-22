use crate::{
    Error, Result, diff,
    runner::{self, Metrics},
    snapshot,
    store::Repo,
};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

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
        .map(|n| (n / 1_000_000) as u64)
}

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

/// Largest `run.json` read; real records are a few KiB.
const MAX_RUN_RECORD: u64 = 1024 * 1024;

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

impl Run {
    fn valid_for(&self, id: &str) -> bool {
        self.schema_version == 1
            && self.id == id
            && matches!(self.base.len(), 40 | 64)
            && self.base.bytes().all(|b| b.is_ascii_hexdigit())
    }

    fn save(&self, dir: &Path) -> Result<()> {
        let tmp = dir.join("run.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?).map_err(io)?;
        fs::rename(tmp, dir.join("run.json")).map_err(io)
    }

    pub fn exit_code(&self) -> i32 {
        if crate::process::cancelled() || self.attempts.iter().any(|a| a.status == "interrupted") {
            130
        } else if self.attempts.iter().any(|a| a.status == "timed_out") {
            124
        } else {
            i32::from(self.failed())
        }
    }
    pub fn failed(&self) -> bool {
        self.attempts.iter().any(|a| a.status != "completed")
    }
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
    fn pretty(&self) -> String {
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
                    Cell::plain(format!("{:.1}s", a.duration_ms as f64 / 1000.0)),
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

fn io(e: std::io::Error) -> Error {
    Error::io("race storage", e)
}

#[derive(Serialize)]
pub struct RunCleanItem {
    pub id: String,
    pub age_secs: u64,
    pub readable: bool,
    pub active_worktree: bool,
    pub eligible: bool,
    pub removed: bool,
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct RunCleanReport {
    pub applied: bool,
    pub items: Vec<RunCleanItem>,
}

/// Previews (default) or removes (`apply`) run records that are readable,
/// at least `min_age` old, and have no worktree still registered as
/// active for them (which would indicate a crashed, unreviewed run).
/// Removing a run deletes its `.git/saw/runs/<id>/` bookkeeping and its
/// `refs/saw/runs/<id>/*` refs; it does not touch worktrees, and it does
/// not touch the base or per-attempt snapshots under `refs/saw/snapshots/`,
/// which remain visible to `log`/`show`/`restore` on their own.
pub fn clean(repo: &Repo, min_age: Duration, apply: bool) -> Result<RunCleanReport> {
    let root = repo.saw_dir().join("runs");
    let rd = match fs::read_dir(&root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RunCleanReport {
                applied: apply,
                items: Vec::new(),
            });
        }
        Err(e) => return Err(io(e)),
    };
    let active = crate::workspace::active_run_ids(repo)?;
    let now = now_ms();
    let mut items = Vec::new();
    for entry in rd {
        let entry = entry.map_err(io)?;
        let Some(id) = entry.file_name().into_string().ok() else {
            continue;
        };
        if !valid_run_id(&id) {
            continue;
        }
        let path = entry.path();
        if !entry.file_type().map_err(io)?.is_dir() {
            continue;
        }
        let age_secs = created_at_ms(&id).map_or(0, |ms| now.saturating_sub(ms) / 1000);
        let pending = path.join("cleanup.json").try_exists().map_err(io)?;
        let record = if pending { "cleanup.json" } else { "run.json" };
        let readable = fs::read(path.join(record))
            .ok()
            .and_then(|d| serde_json::from_slice::<Run>(&d).ok())
            .is_some_and(|r| r.valid_for(&id));
        let active_worktree = active.contains(&id);
        let eligible = readable && !active_worktree && age_secs >= min_age.as_secs();
        let mut item = RunCleanItem {
            id: id.clone(),
            age_secs,
            readable,
            active_worktree,
            eligible,
            removed: false,
            error: None,
        };
        if apply && eligible {
            match remove_run(repo, &id, &path, pending) {
                Ok(()) => item.removed = true,
                Err(e) => item.error = Some(e.to_string()),
            }
        }
        items.push(item);
    }
    items.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(RunCleanReport {
        applied: apply,
        items,
    })
}

fn remove_run(repo: &Repo, id: &str, dir: &Path, pending: bool) -> Result<()> {
    crate::workspace::failpoint("run-remove")?;
    let marker = dir.join("cleanup.json");
    let record = dir.join("run.json");
    if pending && record.try_exists().map_err(io)? {
        return Err(Error::Operational("Conflicting cleanup records".into()));
    }
    let prefix = format!("refs/saw/runs/{id}/");
    let refs = repo
        .git()
        .run(&["for-each-ref", "--format=%(refname) %(objectname)", &prefix])?;
    let mut deletes = String::new();
    for line in refs.lines() {
        if !line.starts_with(&prefix) {
            return Err(Error::Operational("Unexpected run ref".into()));
        }
        deletes.push_str("delete ");
        deletes.push_str(line);
        deletes.push('\n');
    }
    if !pending {
        fs::rename(&record, &marker).map_err(io)?;
    }
    if !deletes.is_empty() {
        repo.git().pipe(
            &["update-ref", "--no-deref", "--stdin"],
            &[],
            deletes.as_bytes(),
        )?;
    }
    for entry in fs::read_dir(dir).map_err(io)? {
        let entry = entry.map_err(io)?;
        if entry.path() == marker {
            continue;
        }
        if entry.file_type().map_err(io)?.is_dir() {
            fs::remove_dir_all(entry.path()).map_err(io)?;
        } else {
            fs::remove_file(entry.path()).map_err(io)?;
        }
    }
    fs::remove_file(marker).map_err(io)?;
    fs::remove_dir(dir).map_err(io)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn execute(
    repo: &Repo,
    agents: &[String],
    prompt: &str,
    setup: Option<&str>,
    check: Option<&str>,
    timeout: Option<Duration>,
    permission_mode: Option<&str>,
) -> Result<Run> {
    // One token for the whole race so Ctrl-C between attempts is observed by every child and by the loop.
    let token = crate::process::current_or_new()?;
    crate::process::with_cancellation(token, || {
        execute_in(repo, agents, prompt, setup, check, timeout, permission_mode)
    })
}

fn execute_in(
    repo: &Repo,
    agents: &[String],
    prompt: &str,
    setup: Option<&str>,
    check: Option<&str>,
    timeout: Option<Duration>,
    permission_mode: Option<&str>,
) -> Result<Run> {
    if agents.len() < 2 {
        return Err(Error::Usage("Supply --agent at least twice".into()));
    }
    if let Some(mode) = permission_mode {
        runner::validate_permission_mode(mode)?;
    }
    for spec in agents {
        runner::validate(spec)?;
    }
    let id = format!(
        "r{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let base = snapshot::create(repo, Some("race base"))?.snapshot;
    let root = repo.saw_dir().join("runs");
    fs::create_dir_all(&root).map_err(io)?;
    let dir = root.join(&id);
    fs::create_dir(&dir).map_err(io)?;
    let mut run = Run {
        schema_version: 1,
        id: id.clone(),
        base: base.id.clone(),
        attempts: agents
            .iter()
            .map(|spec| Attempt {
                agent: spec.clone(),
                status: "interrupted".into(),
                check: None,
                files: None,
                baseline: None,
                result: None,
                duration_ms: 0,
                metrics: Metrics::default(),
            })
            .collect(),
    };
    run.save(&dir)?;
    repo.git().run(&[
        "update-ref",
        "--no-deref",
        &format!("refs/saw/runs/{id}/base"),
        &base.id,
        "",
    ])?;
    for (i, spec) in agents.iter().enumerate() {
        // Remaining attempts keep the pre-published "interrupted" status.
        if crate::process::cancelled() {
            break;
        }
        let n = i + 1;
        let path = env::temp_dir().join(format!("saw-{id}-{n}"));
        if path.exists() || path.starts_with(repo.root()) {
            return Err(Error::Operational("Unsafe worktree location".into()));
        }
        let p = path
            .to_str()
            .ok_or_else(|| Error::Operational("Invalid temporary path".into()))?;
        let logs = dir.join(n.to_string());
        fs::create_dir(&logs).map_err(io)?;
        repo.git()
            .run(&["worktree", "add", "--detach", p, &base.id])?;
        crate::workspace::register(repo, &id, n, &path, &base.id);
        let start = Instant::now();
        let a = &mut run.attempts[i];
        a.status = "failed".into();
        if let Err(e) = attempt(
            &baseline_ref(&id, n),
            &path,
            &logs,
            (spec, permission_mode),
            prompt,
            (setup, check, timeout),
            a,
        ) {
            eprintln!("Attempt {n}: {e}");
            // A stage refused to start because Ctrl-C was already seen.
            if crate::process::cancelled() && a.status == "failed" {
                a.status = "interrupted".into();
            }
        }
        a.duration_ms = start.elapsed().as_millis() as u64;
        if let Some(why) = &a.metrics.drain_error {
            eprintln!("Attempt {n}: agent stream not fully read: {why}");
        }
        if let Some(n_denied) = a.metrics.permission_denials.filter(|&d| d > 0) {
            eprintln!("{}", denial_warning(n, n_denied, permission_mode));
        }
        if let Some(oid) = &a.result {
            repo.git().run(&[
                "update-ref",
                "--no-deref",
                &format!("refs/saw/runs/{id}/{n}"),
                oid,
                "",
            ])?;
        }
        run.save(&dir)?;
        crate::workspace::finish(repo, &id, n);
        eprintln!("Worktree retained for review: {p} (see: saw-my-agent clean)");
        if crate::process::cancelled() {
            break;
        }
    }
    Ok(run)
}
/// Verified with Claude Code 2.1.350: with no mode, edits are
/// refused; with `acceptEdits`, file edits work but shell commands are
/// refused. The worktree is not a sandbox, so broader modes are only named,
/// never recommended.
fn denial_warning(n: usize, denied: u64, mode: Option<&str>) -> String {
    let hint = match mode {
        None => "pass --permission-mode acceptEdits to allow file edits".to_string(),
        Some(m) => format!(
            "--permission-mode {m} still refused some tools (often shell commands); \
             a broader mode such as bypassPermissions also lets the agent run commands \
             outside the worktree"
        ),
    };
    format!(
        "Attempt {n}: the agent reported {denied} permission denial(s); results may be incomplete. {hint}"
    )
}

fn baseline_ref(id: &str, n: usize) -> String {
    format!("refs/saw/runs/{id}/baselines/{n}")
}

fn attempt(
    baseline_ref: &str,
    path: &Path,
    logs: &Path,
    agent: (&str, Option<&str>),
    prompt: &str,
    stages: (Option<&str>, Option<&str>, Option<Duration>),
    a: &mut Attempt,
) -> Result<()> {
    let (spec, permission_mode) = agent;
    let wt = Repo::open(path)?;
    let (setup, check, timeout) = stages;
    if let Some(cmd) = setup {
        let o = runner::shell(path, cmd, timeout.unwrap_or(Duration::from_secs(600)))?;
        if o.code() != 0 {
            a.status = o.interruption().unwrap_or("setup_failed").into();
            return Ok(());
        }
    }
    let before = snapshot::create(&wt, Some("attempt baseline"))?
        .snapshot
        .tree;
    wt.git()
        .run(&["update-ref", "--no-deref", baseline_ref, &before, ""])?;
    a.baseline = Some(before.clone());
    let (metrics, outcome) = runner::run(
        path,
        spec,
        prompt,
        &logs.join("events.jsonl"),
        timeout.unwrap_or(Duration::from_secs(900)),
        permission_mode,
        crate::activity::RecordingMode::for_repo(&wt),
    )?;
    a.metrics = metrics;
    if let Some(status) = outcome.interruption() {
        a.status = status.into();
        return Ok(());
    }
    if !a.metrics.completed {
        return Ok(());
    }
    let result = snapshot::create(&wt, Some("race result"))?.snapshot;
    a.files = Some(diff::diff_trees(wt.git(), &before, &result.tree)?.len());
    a.result = Some(result.id);
    if let Some(cmd) = check {
        let o = runner::shell(path, cmd, timeout.unwrap_or(Duration::from_secs(300)))?;
        if let Some(status) = o.interruption() {
            a.status = status.into();
            return Ok(());
        }
        a.check = Some(o.code() == 0);
    }

    a.status = if a.check == Some(false) {
        "check_failed"
    } else {
        "completed"
    }
    .into();
    Ok(())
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

pub fn adopt(repo: &Repo, target: &str, name: Option<&str>) -> Result<String> {
    let invalid = || Error::Usage("Expected a completed run_id/n".into());
    let (id, n) = target.split_once('/').ok_or_else(invalid)?;
    let n: usize = n.parse().map_err(|_| invalid())?;
    let run = load(repo, Some(id))?;
    let a = run
        .attempts
        .get(n.checked_sub(1).ok_or_else(invalid)?)
        .filter(|a| a.status == "completed")
        .ok_or_else(invalid)?;
    let reference = format!("refs/saw/runs/{id}/{n}");
    let oid = repo.git().run(&["rev-parse", "--verify", &reference])?;
    if a.result.as_deref() != Some(oid.trim()) {
        return Err(invalid());
    }
    let evidence = repo
        .git()
        .run(&["show-ref", "--verify", "--hash", &baseline_ref(id, n)])
        .map_err(|_| Error::Operational("Missing attempt baseline evidence; rerun race".into()))?;
    let baseline = evidence.trim();
    if a.baseline.as_deref() != Some(baseline) {
        return Err(Error::Operational("Attempt baseline mismatch".into()));
    }
    let pinned_base = repo.git().run(&[
        "show-ref",
        "--verify",
        "--hash",
        &format!("refs/saw/runs/{id}/base"),
    ])?;
    if run.base != pinned_base.trim() {
        return Err(Error::Operational("Run base mismatch".into()));
    }
    let branch = name.map_or_else(|| format!("saw/{id}-{n}"), str::to_owned);
    let base = snapshot::resolve(repo, &run.base)?;
    let parent = repo
        .git()
        .run(&["rev-parse", "--verify", &format!("{}^", base.id)])?;
    let parent = parent.trim();
    let original = repo
        .git()
        .run(&["rev-parse", &format!("{parent}^{{tree}}")])?;
    if baseline.len() != parent.len() || !baseline.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let result = repo
        .git()
        .run(&["rev-parse", &format!("{}^{{tree}}", oid.trim())])?;
    let dirty = diff::diff_trees(repo.git(), original.trim(), baseline)?;
    let mut records = String::new();
    for ch in diff::diff_trees(repo.git(), baseline, result.trim())? {
        if snapshot::sensitive(&ch.path)
            || dirty.iter().any(|d| {
                d.path == ch.path
                    || d.path.starts_with(&format!("{}/", ch.path))
                    || ch.path.starts_with(&format!("{}/", d.path))
            })
        {
            return Err(Error::Usage(
                "Adoption conflicts with baseline edits; review manually".into(),
            ));
        }
        records.push_str(&format!("{} {}\t{}\0", ch.new_mode, ch.new_oid, ch.path));
    }
    let tree = snapshot::tree_from_index(repo, Some(parent), &records)?;
    let commit = repo.git().run(&[
        "commit-tree",
        &tree,
        "-p",
        parent,
        "-m",
        &format!("Adopt {id}/{n}"),
    ])?;
    repo.git().run(&["branch", "--", &branch, commit.trim()])?;
    Ok(branch)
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
