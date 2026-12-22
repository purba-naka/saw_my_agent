//! Running a race: one isolated worktree per attempt.

use super::{Attempt, Run, baseline_ref, io};
use crate::{
    Error, Result, diff,
    runner::{self, Metrics},
    snapshot,
    store::Repo,
};
use std::{
    env, fs,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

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
