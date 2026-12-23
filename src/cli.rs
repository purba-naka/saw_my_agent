use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "saw-my-agent",
    version,
    about = "Run coding agents safely, then compare their results fairly."
)]
pub struct Cli {
    /// Print machine-readable JSON instead of human output.
    #[arg(long, global = true)]
    pub json: bool,

    #[arg(
        long,
        global = true,
        requires = "json",
        help = "Wrap --json output in a versioned data envelope"
    )]
    pub json_envelope: bool,

    /// Repository path (default: current directory).
    #[arg(long, global = true, value_name = "PATH")]
    pub repo: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    #[command(about = "Run agents in separate worktrees (sequentially)")]
    Race {
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
        timeout: Option<u64>,
        #[arg(long)]
        prompt: String,
        #[arg(long = "agent", required = true)]
        agents: Vec<String>,
        #[arg(long)]
        check: Option<String>,
        #[arg(long)]
        setup: Option<String>,
        /// Forwarded as `--permission-mode` to Claude Code (e.g. acceptEdits);
        /// without it, Claude refuses edits. Not accepted with maki agents.
        #[arg(long)]
        permission_mode: Option<String>,
    },
    Compare {
        id: Option<String>,
    },
    Adopt {
        attempt: String,
        #[arg(long)]
        branch: Option<String>,
    },
    /// Create the tool's state directory inside .git.
    Init,
    /// Check the environment and repository health.
    Doctor {
        /// Remove stale temporary files.
        #[arg(long)]
        fix: bool,
    },
    /// Capture the working tree (including untracked files) as a snapshot.
    Snapshot {
        #[arg(short, long)]
        message: Option<String>,
    },
    /// List snapshots, newest first.
    Log {
        /// Maximum number of entries to list (at least 1).
        #[arg(short = 'n', long, default_value_t = 20,
              value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
        limit: usize,
        /// List race runs instead of snapshots.
        #[arg(long)]
        runs: bool,
    },
    /// Show what the last guard session changed, or details of one snapshot.
    Show {
        /// Snapshot to show; omit to show the last guard session.
        id: Option<String>,
        /// Also print the content changes (unified diff).
        #[arg(long)]
        patch: bool,
    },
    /// Show file changes between two snapshots, or a snapshot and the working tree.
    Diff {
        a: String,
        b: Option<String>,
    },
    /// Make the working tree, or only some files, match a snapshot. Dry run
    /// unless --apply.
    Restore {
        #[arg(long, requires = "delete_new")]
        expected_tree: Option<String>,
        id: String,
        /// Restore only these files and folders (default: everything).
        paths: Vec<PathBuf>,
        /// Actually modify files (a safety snapshot is taken first).
        #[arg(long)]
        apply: bool,
        /// Also delete files created after the snapshot.
        #[arg(long)]
        delete_new: bool,
    },
    #[command(about = "Preview or apply rollback of an interrupted restore")]
    Recover {
        #[arg(long)]
        apply: bool,
    },
    #[command(
        about = "Preview or remove finished, verified race worktrees (or, with --runs, run records)"
    )]
    Clean {
        /// Only consider entries at least this old (e.g. 30s, 10m, 2h, 7d).
        #[arg(long)]
        older_than: Option<String>,
        /// Actually remove eligible entries (dry run otherwise).
        #[arg(long)]
        apply: bool,
        /// Clean run records (.git/saw/runs) instead of worktrees.
        #[arg(long)]
        runs: bool,
    },
    /// Browse what agents did: every tool call with its input, expandable.
    Activity {
        /// Show only this session (label or part of it, e.g. a Claude session id or `run/n`).
        session: Option<String>,
        /// Print an outline instead of opening the interactive browser.
        #[arg(long)]
        text: bool,
        /// With --text, include the full input of every call (and, with
        /// --changes, each changed file's patch).
        #[arg(long, requires = "text")]
        expand: bool,
        /// Include each session's file changes in --text or --json output.
        #[arg(long, conflicts_with_all = ["storage", "prune_days", "recover_prune"])]
        changes: bool,
        /// Add observations, tool timing and file use per session to --text or --json output.
        #[arg(long, conflicts_with_all = ["storage", "prune_days", "recover_prune"])]
        insights: bool,
        /// Add new packages, their origin and other risky steps per session to --text or --json output.
        #[arg(long, conflicts_with_all = ["storage", "prune_days", "recover_prune"])]
        attention: bool,
        /// Report hook log and quarantine sizes.
        #[arg(long,conflicts_with_all=["prune_days","recover_prune","session","text"])]
        storage: bool,
        /// Preview quarantine of owned, closed hook sessions older than N days.
        #[arg(long,conflicts_with_all=["recover_prune","session","text"],value_parser=clap::value_parser!(u64).range(1..))]
        prune_days: Option<u64>,
        /// Confirm quarantine using the exact preview token.
        #[arg(long, requires_all=["prune_days","expected"])]
        apply: bool,
        #[arg(long, requires = "apply")]
        expected: Option<String>,
        /// Roll back an interrupted quarantine, never overwrite newer files.
        #[arg(long,conflicts_with_all=["session","text"])]
        recover_prune: bool,
    },
    /// Called by Claude Code after each tool call (record it); or set that up.
    Hook {
        /// Inspect local and user hook configuration without modifying settings.
        #[arg(long, conflicts_with_all = ["install", "print_config"])]
        status: bool,
        /// Add the hook to .claude/settings.local.json in this repository.
        #[arg(long, conflicts_with = "print_config")]
        install: bool,
        /// Preview removal of standard local saw-my-agent hooks.
        #[arg(long, conflicts_with_all=["install","status","print_config"])]
        uninstall: bool,
        /// Use user settings for all Git repositories (metadata only).
        #[arg(long, conflicts_with = "status")]
        global: bool,
        /// Confirm global installation or local/global removal.
        #[arg(long, conflicts_with_all=["status","print_config"])]
        apply: bool,
        /// Print the Claude Code settings (with --maki: the Maki plugin) that
        /// enable the hook.
        #[arg(long)]
        print_config: bool,
        /// The caller is Maki, not Claude Code.
        #[arg(long, conflicts_with_all=["install","uninstall","status","apply"])]
        maki: bool,
        /// Read events, one JSON object per line, from this file, not stdin.
        #[arg(
            long,
            value_name = "PATH",
            requires = "maki",
            conflicts_with = "print_config"
        )]
        payload_file: Option<PathBuf>,
    },
    /// Snapshot, run a command in place, snapshot again, and summarize changes.
    Guard {
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
        timeout: Option<u64>,
        #[arg(required = true, allow_hyphen_values = true, last = true)]
        command: Vec<String>,
    },
}
