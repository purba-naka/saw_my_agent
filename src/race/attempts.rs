//! Running a race: one isolated worktree per attempt.

use super::{Attempt, Run, SCHEMA_VERSION, baseline_ref, io};
use crate::{
    Error, Result, diff,
    runner::{self, Metrics},
    snapshot,
    store::Repo,
};
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DEFAULT_SETUP_TIMEOUT: Duration = Duration::from_secs(600);
const DEFAULT_AGENT_TIMEOUT: Duration = Duration::from_secs(900);
const DEFAULT_CHECK_TIMEOUT: Duration = Duration::from_secs(300);

/// What every attempt of one race is asked to do.
struct Task<'a> {
    prompt: &'a str,
    setup: Option<&'a str>,
    check: Option<&'a str>,
    /// Replaces each stage's default timeout.
    timeout: Option<Duration>,
    permission_mode: Option<&'a str>,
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
    let task = Task {
        prompt,
        setup,
        check,
        timeout,
        permission_mode,
    };
    // One token for the whole race so Ctrl-C between attempts is observed by every child and by the loop.
    let token = crate::process::current_or_new()?;
    crate::process::with_cancellation(token, || execute_in(repo, agents, &task))
}

fn execute_in(repo: &Repo, agents: &[String], task: &Task) -> Result<Run> {
    validate_request(agents, task.permission_mode)?;
    let (mut run, dir) = create_run(repo, agents)?;
    for (i, spec) in agents.iter().enumerate() {
        // Remaining attempts keep the pre-published "interrupted" status.
        if crate::process::cancelled() {
            break;
        }
        let n = i + 1;
        let (path, logs) = add_worktree(repo, &run, &dir, n)?;
        run_attempt(&run.id, n, &path, &logs, spec, task, &mut run.attempts[i]);
        report_problems(n, &run.attempts[i], task.permission_mode);
        publish_attempt(repo, &run, &dir, n)?;
        eprintln!(
            "Worktree retained for review: {} (see: saw-my-agent clean)",
            path.display()
        );
        if crate::process::cancelled() {
            break;
        }
    }
    Ok(run)
}

/// Rejects bad input before anything is written.
fn validate_request(agents: &[String], permission_mode: Option<&str>) -> Result<()> {
    if agents.len() < 2 {
        return Err(Error::Usage("Supply --agent at least twice".into()));
    }
    if let Some(mode) = permission_mode {
        runner::validate_permission_mode(mode)?;
    }
    for spec in agents {
        runner::validate(spec)?;
        // Dropping the flag for Maki would run it with fewer limits than asked.
        if permission_mode.is_some() && spec.split(':').next() == Some("maki") {
            return Err(Error::Usage(
                "maki does not accept --permission-mode in a race; it applies its own \
                 permissions.toml. Leave the flag out, or race maki separately"
                    .into(),
            ));
        }
    }
    Ok(())
}

/// Takes the base snapshot, then publishes the run record (every attempt still
/// "interrupted") and the base ref.
fn create_run(repo: &Repo, agents: &[String]) -> Result<(Run, PathBuf)> {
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
    let run = Run {
        schema_version: SCHEMA_VERSION,
        id: id.clone(),
        base: base.id.clone(),
        attempts: agents.iter().map(|spec| pending_attempt(spec)).collect(),
    };
    run.save(&dir)?;
    repo.git().run(&[
        "update-ref",
        "--no-deref",
        &format!("refs/saw/runs/{id}/base"),
        &base.id,
        "",
    ])?;
    Ok((run, dir))
}

fn pending_attempt(spec: &str) -> Attempt {
    Attempt {
        agent: spec.to_owned(),
        status: "interrupted".into(),
        check: None,
        files: None,
        baseline: None,
        result: None,
        duration_ms: 0,
        metrics: Metrics::default(),
    }
}

/// Creates the log directory and the detached worktree of attempt `n`, and
/// registers the worktree as active. Returns `(worktree, logs)`.
fn add_worktree(repo: &Repo, run: &Run, dir: &Path, n: usize) -> Result<(PathBuf, PathBuf)> {
    let id = &run.id;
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
        .run(&["worktree", "add", "--detach", p, &run.base])?;
    crate::workspace::register(repo, id, n, &path, &run.base);
    Ok((path, logs))
}

/// Runs one attempt and records its outcome in `a`. A failing attempt is
/// reported but does not stop the race.
fn run_attempt(
    id: &str,
    n: usize,
    path: &Path,
    logs: &Path,
    spec: &str,
    task: &Task,
    a: &mut Attempt,
) {
    let start = Instant::now();
    a.status = "failed".into();
    if let Err(e) = attempt(&baseline_ref(id, n), path, logs, spec, task, a) {
        eprintln!("Attempt {n}: {e}");
        // A stage refused to start because Ctrl-C was already seen.
        if crate::process::cancelled() && a.status == "failed" {
            a.status = "interrupted".into();
        }
    }
    a.duration_ms = start.elapsed().as_millis() as u64;
}

fn report_problems(n: usize, a: &Attempt, permission_mode: Option<&str>) {
    if let Some(why) = &a.metrics.drain_error {
        eprintln!("Attempt {n}: agent stream not fully read: {why}");
    }
    if let Some(n_denied) = a.metrics.permission_denials.filter(|&d| d > 0) {
        eprintln!("{}", denial_warning(n, n_denied, permission_mode));
    }
}

/// Pins the result ref, saves the record and only then marks the worktree as
/// no longer active.
fn publish_attempt(repo: &Repo, run: &Run, dir: &Path, n: usize) -> Result<()> {
    let id = &run.id;
    if let Some(oid) = &run.attempts[n - 1].result {
        repo.git().run(&[
            "update-ref",
            "--no-deref",
            &format!("refs/saw/runs/{id}/{n}"),
            oid,
            "",
        ])?;
    }
    run.save(dir)?;
    crate::workspace::finish(repo, id, n);
    Ok(())
}

/// Verified with Claude Code 2.1.350: with no mode, edits are
/// refused; with `acceptEdits`, file edits work but shell commands are
/// refused. The worktree is not a sandbox, so broader modes are only named,
/// never recommended.
pub(super) fn denial_warning(n: usize, denied: u64, mode: Option<&str>) -> String {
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

/// Setup, agent and check inside one worktree. Stops early, leaving the
/// matching status in `a`, as soon as a stage does not succeed.
fn attempt(
    baseline_ref: &str,
    path: &Path,
    logs: &Path,
    spec: &str,
    task: &Task,
    a: &mut Attempt,
) -> Result<()> {
    let wt = Repo::open(path)?;
    if let Some(cmd) = task.setup {
        let o = runner::shell(path, cmd, task.timeout.unwrap_or(DEFAULT_SETUP_TIMEOUT))?;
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
        task.prompt,
        &logs.join("events.jsonl"),
        task.timeout.unwrap_or(DEFAULT_AGENT_TIMEOUT),
        task.permission_mode,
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
    if let Some(cmd) = task.check {
        let o = runner::shell(path, cmd, task.timeout.unwrap_or(DEFAULT_CHECK_TIMEOUT))?;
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
