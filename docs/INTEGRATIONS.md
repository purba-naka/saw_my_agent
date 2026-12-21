# Integrations

Rule: use documented, user-facing interfaces. Do not read or write private session files (for example `~/.claude/projects/*.jsonl`) as a foundation.

## MVP adapters

Current implementation (2026-12-21): `src/runner.rs` spawns both agents as `<name> --print --output-format stream-json --verbose [--model M] -- <prompt>` with stdin null and stderr discarded; there is no `extra_args` support. Any `total_cost_usd` that is missing or `<= 0` is recorded as unknown (`None`); stderr warnings are not inspected. The invocation lines below are the design targets.

### claude (Claude Code headless)

- Invocation: `claude -p "<prompt>" --output-format stream-json --verbose [--model M] [extra_args]` with `cwd` = worktree.
- Verified (E1): works in a git worktree; emits `system/init`, `assistant`, `user`, `result`; `result` has `session_id`, `total_cost_usd`, `usage`.
- Parser rules: ignore unknown event types and fields; do not rely on key order; drop `init`/`commands_changed` payloads; keep `thinking` blocks out.
- Known noise: `thinking_tokens`, `rate_limit_event`.
- Risks: flag/JSON drift between versions. Mitigation: fixtures per version, `doctor` prints version.

### maki (maki.sh headless)

- Invocation: `maki "<prompt>" --print --output-format stream-json --verbose [extra_args]`, `cwd` = worktree.
- Verified (E1): same event families; `result` includes `session_id`, `duration_ms`, `num_turns`, `usage`.
- Cost caveat: `total_cost_usd` is 0.0 when the model has no price; stderr warns. Treat as `Cost::Unknown` when that warning is seen or cost is exactly 0 with nonzero tokens. `--max-budget-usd` is not enforced in that case.
- Docs-only (not tested): `--fork-session`, `session export/import`, one process per session, Lua hooks.

### mock

A deterministic fixture agent (see TESTING.md) that emits canned stream-json and applies scripted file changes. Required for CI and all development.

## Planned (post-MVP)

| Target | Interface | Status |
|---|---|---|
| Per-Bash snapshots | Claude Code hooks, maki `tool.bash.input` slot | Unverified (E6) |
| Conversation fork | `--resume --fork-session` (claude, maki) | Unverified (E7) |
| Codex | App Server JSON-RPC (`thread/start`, `thread/fork`) | Docs-only |
| ACP clients/agents | ACP JSON-RPC | Fork is a draft RFD |
| OpenTelemetry/OpenInference export | OTLP | Not researched |

## Not integrating (and why)

- Google ADK, LangGraph: in-process framework state, not coding-agent workspaces; they already provide rewind/time travel.
- MCP: tool protocol; does not provide recording or restore.
- A2A: not verified; no known need.

## Adapter contract (internal)

```rust
trait Agent {
    fn name(&self) -> &str;
    fn build_command(&self, spec: &AgentSpec, prompt: &str, cwd: &Path) -> Command;
    fn parse_line(&self, line: &str) -> ParsedLine;   // tolerant
    fn finalize_cost(&self, usage: &Usage, reported: Option<f64>, stderr: &str) -> Cost;
}
```

Introduce the trait when the second implementation (mock) exists. Do not design for Codex yet.

Status (2026-12-21): not implemented. There is no `adapters` module or `Agent` trait; agent spec validation, command construction and stream parsing live in `src/runner.rs`, and `mock:pass`/`mock:fail` are handled in-process there.
