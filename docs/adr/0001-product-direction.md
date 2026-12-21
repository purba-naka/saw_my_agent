# ADR 0001: Product direction

Status: Accepted (2026-12-17). Revisit after M0 and after two weeks of real Guard use.

## Context

The original idea, "TimeFork: Git for AI agent execution", overlaps several existing projects (asjad3/timefork, Kunj157/wyrdline, OrcaReplay, agent-fork) and native features (Claude Code checkpoints, session fork). The author's real pains: (1) comparing two models on the same task, (2) agents damaging files via Bash. The author uses Claude Code and maki, on Windows, and wants a learning project plus something usable by others.

## Decision

Build `saw_my_agent`: a Git-based safety net (Guard) followed by an experiment runner (Race) with honest comparison. Order: Guard first, Race second. Drop for now: cross-agent forking, bisect, merge, replay, portable context, TUI, SDK, server.

## Alternatives considered

| Option | Why not chosen |
|---|---|
| Git-for-agents (full time machine) | Crowded; CoW approaches are faster on macOS/Linux |
| Universal agent debugger | Observability platforms dominate; large adapter surface |
| Portable context format | Agent state is proprietary; speculative |
| Agent execution database | Low user pull; good as internal detail only |
| Contribute to an existing project | Possible fallback after SMA-004 |

Weighted decision matrix (subjective, in the discovery discussion): Guard 400, Race 370, Git-for-agents 330, Exec DB 310, Debugger 235, Portable context 220.

## Consequences

Small scope, achievable solo, strong Rust learning (process, git plumbing, serde, concurrency). Risk of overlap with competitors; mitigated by SMA-004 and a staged release.

## Trade-offs

Narrower than the original vision; Windows-first Git approach is slower than CoW.

## Revisit when

SMA-004 shows an existing tool already covers Race; E8 shows snapshots cannot recover typical Bash damage; or real use shows comparison is rare.
