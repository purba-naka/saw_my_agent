# Data Model and Execution Semantics

The structs below mirror the current source (`src/race.rs`, `src/runner.rs`). Serialization: JSON via serde. Persisted documents have `schema_version` (`run.json`: 1; worktree registry entries: 2, v1 still readable). Events carry `v` instead.

## Entities (MVP)

| Entity | Responsibility | Id | Stored in |
|---|---|---|---|
| Snapshot | Immutable capture of workspace files | Git commit id (short alias) | `refs/saw/snapshots/<id>`, newest also `refs/saw/latest` |
| Run | One invocation of `race` (guard does not create a Run) | `r<nanoseconds since epoch>` | `.git/saw/runs/<run_id>/run.json` |
| Attempt | One agent spec executed in one worktree | `<run_id>/<n>` (n from 1) | embedded in `run.json`; refs `refs/saw/runs/<run_id>/baselines/<n>` and `/<n>` |
| Event | Minimal record of an agent stream line | `seq` within attempt | `runs/<run_id>/<n>/events.jsonl` |
| Check | Pass/fail of the user check command | `check: Option<bool>` in Attempt | `run.json` |
| Agent spec | `claude[:model]`, `maki[:model]`, `mock:pass`, `mock:fail` | n/a | `agent` string in Attempt |

Deferred entities (not built): Project, Session, Checkpoint-as-branching-node, Branch, Experiment, PortableContext, Evaluation (beyond check), Artifact, Capabilities/adapter trait, structured Cost.

## Current Rust (abridged)

```rust
struct Run {                    // run.json
    schema_version: u32,        // 1
    id: String,
    base: String,               // base snapshot commit id
    attempts: Vec<Attempt>,
}

struct Attempt {
    agent: String,              // spec as given
    status: String,             // pre-written "interrupted"; then e.g. "failed", "setup_failed", timeout/cancel status
    check: Option<bool>,
    files: Option<usize>,       // changed files vs baseline; None = unknown
    baseline: Option<String>,   // post-setup tree; serde(default) for old runs
    result: Option<String>,     // result snapshot commit id
    duration_ms: u64,
    metrics: Metrics,
}

struct Metrics {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    // input/output/cache tokens: sum over modelUsage (whole session incl. subagents),
    // falling back to usage (main conversation only)
    cache_read_tokens: Option<u64>,      // usage.cache_read_input_tokens
    cache_creation_tokens: Option<u64>,  // usage.cache_creation_input_tokens
    permission_denials: Option<u64>,     // count of permission_denials; inputs never stored
    subagents: Option<u64>,              // top-level Agent/Task tool calls; known once the result arrives
    cost_usd: Option<f64>,      // only if reported > 0; otherwise unknown, never $0
    session_id: Option<String>, // opaque, validated
    completed: bool,
    dropped_events: u64,        // oversized (>1 MiB), invalid, or over the 100,000 cap
}
```

Each `events.jsonl` line is `{"v":1,"seq":n,"kind":k}` with `k` in `session_started`, `text`, `tool_call`, `tool_result`, `result`. No text, tool inputs or outputs are stored. Unknown event types are skipped without failing parsing.

`adopt` requires the `refs/saw/runs/<id>/base`, `baselines/<n>` and `<n>` refs to agree with `run.json`; older runs without them are readable but cannot be adopted. `clean --runs` writes `cleanup.json` first so an interrupted deletion can be resumed.

## Operation semantics

| Term | Meaning in this project | Guarantees |
|---|---|---|
| snapshot | Capture dirty, non-ignored tree as a Git commit under `refs/saw/` | Does not alter index/branches/worktree; content recoverable |
| record | Persist minimal event kinds and metrics for an attempt | Best effort; observable behavior only; no content stored |
| guard | snapshot, run command in place, snapshot, report | Detects changes; cannot attribute edits to agent vs user |
| restore | Make working tree, or chosen paths, match a snapshot | Dry-run default; safety snapshot before apply; ignored files untouched; `--delete-new` needs a full snapshot id and `--expected-tree`; not atomic across files |
| race | Run N attempts from one snapshot in isolated worktrees | Same starting files; no determinism of model output |
| check | User-defined command run in the attempt worktree | Exit code is the verdict; flaky checks are the user's concern (can `--check-runs N` later) |
| compare | Normalized side-by-side report | Unknown stays unknown |
| adopt | Create a Git branch (default `saw/<id>-<n>`) from an attempt result | Never touches working tree or current branch |
| rerun | Not implemented | n/a |

Terms intentionally not implemented in MVP: `fork` (conversation-level; native in agents, tracked as post-MVP E7), `replay` (only "recorded replay" of stored events could be offered later; no live replay), `checkout`/`resume` (agent-native), `merge`.

### Is merge meaningful?

For execution history: no. Conversations and tool traces have no meaningful union. For results: yes, but only as code, which Git already does (`adopt` produces a branch; the user merges with Git). Do not build a merge feature.

### External side effects

Not captured, not reversible, not replayed. Reports must say so. `race` runs agents with real credentials unless the user sandboxes them; docs must warn that two agents running the same prompt may both execute side effects (push, deploy, API writes).

### Incomplete sessions

Attempts are written as `interrupted` before they start, so a crash leaves that status. Partial `events.jsonl` is kept and the worktree is retained; no result snapshot is taken unless the agent completed. A run is only deleted by `clean --runs --apply`.

### Event ordering

Events within one attempt are ordered by arrival on stdout (single reader), numbered `seq`. There are no timestamps and no cross-attempt ordering; attempts run sequentially.

### Keeping filesystem and conversation state in sync

MVP does not restore conversations. An attempt's conversation lives in the agent's own session store; we store only `session_id` as an opaque reference. If the user restores files with `restore`, the agent's native session is unaffected; this is documented, not hidden.

## Privacy and redaction

Events store only the kind and sequence number: no tool names, inputs, outputs, text, or system/init payload (it lists local skills and absolute paths, observed in E1). Agent stderr is discarded. Separate activity logs can contain secrets. Real race attempts write `<attempt>/activity.jsonl`; Claude hooks append to `.git/saw/activity/<session>.jsonl`. Hook v2 JSONL includes event name, session ID, timestamp and optional guard and agent IDs and agent kind. Tool records with a recorded input also carry `root`, the absolute path of the checkout the call ran in, so linked worktrees are not mistaken for outside paths, and `cwd` when its file path is relative. Attention findings are computed when viewed, from the log, Git objects and `node_modules`, and never stored. Discovery adds derived flags to a session, never stored in the log: `log_full` (within 64 KiB of its cap), `shared_guard` (another hook log names the same guard) and `not_loaded` (over the read limit, so its calls are unknown). Tool records add tool, policy-limited input, optional call ID, outcome, duration, error and subagent flag. Agent calls add `launched_agent` and `launch`, the only values read from `tool_response` (ADR 0008); race subagent calls add `parent_call`. `SubagentStop` markers may carry `untyped: true` when Claude sent no agent type; only those, without a recorded start, are treated as internal agents. Identifiers are re-validated when logs are read. Session sources are `hook`, `race` and `guard` (a guard run without hook records). File changes are derived on demand from guard manifests or race evidence refs, never stored. Readers accept v1 without migration. Race stream records are scoped by run and attempt. Session markers do not count as tool calls. The first SessionStart creating a new log also creates a sibling `.owner` file. Guard manifests in `guards/<guard_id>/guard.json` link before/after snapshot IDs. A live lock and matching repository manifest are required to associate hooks with a guard. Inputs over 16 KiB (2 KiB in preview mode), measured as compact JSON, become `{"_truncated":true,"_bytes":n,"preview":...}` with a preview of at most 2 KiB, plus whichever of the top-level strings `file_path`, `notebook_path`, `path`, `command`, `pattern`, `url` and `description` (`Agent`/`Task` only) are present (ADR 0009). Each kept field is cut on a character boundary to at most 2 KiB (512 bytes in preview mode), counted as JSON-escaped bytes without quotes; no other field is copied, though the preview itself is raw input text. A truncated preview-mode `input` is at most 8 KiB serialized. In metadata mode, `input` and `error` are null. Preview mode omits errors. Full mode retains capped input and hook failure text. Neither previews nor full inputs are redacted. Treat logs and exported activity as private.
