# ADR 0003: Integration strategy

Status: Accepted (2026-12-17). Revisit after E6/E7 and when a third adapter is requested.

## Context

Agent integrations differ widely. Experiments (E1) showed Claude Code and maki both support headless `--output-format stream-json` with similar event families. Native session fork exists for both (docs), but forks conversation only. Private session files are undocumented and unstable.

## Decision

- Integrate through documented headless CLI interfaces and stream-json over stdout, via a subprocess.
- One tolerant parser for Claude-compatible streams, with per-agent quirks.
- Mock agent for all automated tests.
- Do not read or write private session stores.
- Treat cost as `Reported | Estimated | Unknown`.
- Defer protocol servers (ACP, MCP, A2A), OTel export, Codex App Server, and hooks until validated.

## Alternatives considered

| Option | Reason deferred |
|---|---|
| ACP client | Fork is a draft; no filesystem snapshot; more complexity |
| Codex App Server JSON-RPC | Needs async-ish bidirectional protocol; not used by the author yet |
| Parse private transcripts | Unstable; breaks on updates |
| OTel ingestion | Does not give workspace control |
| Hooks first | Not verified; adds per-agent configuration burden |

## Consequences

Fast path to a working Race. Parser drift risk managed by fixtures and `doctor` version output. Cost comparison may be incomplete.

## Trade-offs

Narrow adapter set; limited to what headless output exposes.

## Revisit when

Agent output format changes break fixtures; hooks (E6) prove reliable; Codex support is requested; ACP `session/fork` stabilizes.
