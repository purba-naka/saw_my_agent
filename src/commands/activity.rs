//! `activity`: the recorded-session browser and storage maintenance.

use std::path::Path;

use super::print_json;
use crate::cli::Cli;
use crate::error::Result;
use crate::snapshot;
use crate::store::Repo;
use crate::style::{self, Stream};

// One parameter per command-line flag of this subcommand.
#[allow(clippy::too_many_arguments)]
pub(super) fn activity(
    cli: &Cli,
    start: &Path,
    session: &Option<String>,
    text: bool,
    expand: bool,
    changes: bool,
    insights: bool,
    attention: bool,
    storage: bool,
    prune_days: Option<u64>,
    apply: bool,
    expected: &Option<String>,
    recover_prune: bool,
) -> Result<i32> {
    let repo = Repo::open(start)?;
    if storage || prune_days.is_some() || recover_prune {
        let report =
            crate::retention::run(&repo, prune_days, apply, recover_prune, expected.as_deref())?;
        print_json(&report, cli.json_envelope)?;
        return Ok(0);
    }
    let reload = || crate::activity::discover_matching(&repo, session.as_deref());
    let sessions = reload()?;
    let interactive = !cli.json
        && !text
        && style::on(Stream::Out)
        && std::io::IsTerminal::is_terminal(&std::io::stdin());
    // Change sets cost Git calls, so they are only computed on
    // request (insights and attention read them too), one session at a time. The
    // cache diffs a guard shared by several (resumed) sessions once.
    let detailed = changes || insights || attention;
    let mut change_cache = std::collections::HashMap::new();
    let snapshots = if detailed && !interactive {
        snapshot::list(&repo)?
    } else {
        Vec::new()
    };
    let mut change_sets = |session: &crate::activity::Session| {
        crate::changes::for_session_cached(&repo, session, &snapshots, &mut change_cache)
    };
    if cli.json && detailed {
        #[derive(serde::Serialize)]
        struct Detailed<'a> {
            #[serde(flatten)]
            session: &'a crate::activity::Session,
            #[serde(skip_serializing_if = "Option::is_none")]
            changes: Option<Vec<crate::changes::ChangeSet>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            insights: Option<crate::insights::Insights>,
            #[serde(skip_serializing_if = "Option::is_none")]
            attention: Option<crate::attention::Attention>,
        }
        let mut out: Vec<Detailed> = Vec::with_capacity(sessions.len());
        for session in &sessions {
            let sets = change_sets(session);
            let found = insights.then(|| crate::insights::analyse(session, &sets, repo.root()));
            let risky = attention.then(|| attend(&repo, session, &sets));
            out.push(Detailed {
                session,
                changes: changes.then_some(sets),
                insights: found,
                attention: risky,
            });
        }
        print_json(&out, cli.json_envelope)?;
    } else if cli.json {
        print_json(&sessions, cli.json_envelope)?;
    } else if interactive {
        crate::tui::run(sessions, &repo, reload)?;
    } else if sessions.is_empty() {
        println!(
            "No recorded activity yet.\nInteractive Claude Code sessions: saw-my-agent hook --install\nRaces record it automatically."
        );
    } else if detailed {
        let colour = style::on(Stream::Out);
        for session in &sessions {
            print!(
                "{}",
                crate::activity::render_text(std::slice::from_ref(session), expand, colour)
            );
            let sets = change_sets(session);
            if changes {
                print!(
                    "{}",
                    crate::changes::render_text(&repo, &sets, expand, colour)
                );
            }
            if attention {
                let found = attend(&repo, session, &sets);
                print!("{}", crate::attention::render_text(&found, session, colour));
            }
            if insights {
                let found = crate::insights::analyse(session, &sets, repo.root());
                print!("{}", crate::insights::render_text(&found, session, colour));
            }
        }
    } else {
        print!(
            "{}",
            crate::activity::render_text(&sessions, expand, style::on(Stream::Out))
        );
    }
    Ok(0)
}

fn attend(
    repo: &Repo,
    session: &crate::activity::Session,
    sets: &[crate::changes::ChangeSet],
) -> crate::attention::Attention {
    let packages = crate::attention::compare_packages(repo, sets);
    crate::attention::analyse(session, sets, &packages, repo.root())
}
