# 0008. Derive session changes from snapshots; link subagents by verified IDs

## Context

v0.3 shows what a session changed and which Agent call launched each subagent. Guessing either from timestamps would mislead.

## Decision

- File changes are computed on demand, read-only, between saw snapshots: a hook session through the `guard_id` on its records and the guard's manifest, a race attempt through `run.json` checked against its evidence refs. Nothing new is stored; the browser never captures the working tree.
- A guard's changes are presented as whole-working-tree changes during the guarded command, not as the agent's own edits. Missing or untrusted evidence yields a note, never a guess.
- For Agent calls only, the hook stores `tool_response.agentId` and `status` (`completed` / `async_launched`). These are identifiers, kept in every recording mode except `off`; no other `tool_response` field is persisted. E22 (Claude Code 2.1.353) verified `agentId` equals the subagent's `agent_id` for foreground and background subagents. Race streams link via `parent_tool_use_id`.
- `SubagentStop` without a matching `SubagentStart` and with an empty agent type is an internal Claude Code agent (hooks reference) and is not shown as a subagent.

## Consequences

Sessions without `guard` cannot show changes. Concurrent user edits appear in a guard's changes. If Claude Code stops providing `agentId`, calls fall back to flat rows. Patches show file contents locally and may contain secrets.
