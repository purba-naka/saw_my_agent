# Testing and Reliability

Principle: all development and CI run without network access or API keys.

## Layers

| Layer | What | Tools |
|---|---|---|
| Unit | pure logic: restore planning, diff model, parsers, ranking | built-in `#[test]` |
| Integration | real `git` in temp repos (snapshot, worktree, adopt) | `tempfile`, helper `TempRepo` (`tests/common`) |
| CLI | exit codes, stdout, JSON shape | `std::process::Command` + `env!("CARGO_BIN_EXE_saw-my-agent")` (`tests/cli/`) |
| Snapshot/golden | parsed fixtures, report rendering | `insta` (planned, not a dependency yet) |
| Property | restore round-trip, snapshot tree equals file set | `proptest` (planned, not a dependency yet) |
| Manual/smoke | real claude and maki, tiny prompts, budget capped | script, opt-in, never in CI |

## Running the tests

- Windows: `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test`. Because `cargo test` runs in parallel, timing-sensitive tests can fail under load: `process::lifecycle_tests::fast_path_spawn_git_has_bounded_overhead` (`src/process/lifecycle_tests.rs`, 20 spawns < 2 s; observed failing in a parallel Windows run, 0.86 s alone) and `pipe_with_stdin_data_completes_promptly` (`tests/snapshot_restore/`, 2 s bound); rerun with `cargo test -- --test-threads=1`.
- Doctor tests probe `claude` and `maki` on `PATH`. For deterministic results run them with `PATH` limited to the directory containing `git`. `doctor_outside_repository_fails_with_json_fail_level` (`tests/cli/doctor.rs`) is `#[ignore]` for this reason; run it with `cargo test -- --ignored` under that restricted `PATH`.
- Linux: use Docker (e.g. a `rust` image with Git) with dependencies vendored beforehand (`cargo vendor` plus the matching `.cargo/config.toml` source replacement) and the container started with `--network none`, so the suite proves it needs no network.
- macOS: UNVERIFIED (no runner available).

## Mock agent

Current state: there is no `tools/mock-agent` package. Tests use the built-in agent specs `mock:pass` and `mock:fail` (`src/runner.rs`). The design below is planned.

A workspace member `tools/mock-agent` (publish = false). It accepts a script path (JSON) describing: events to emit with delays, files to create/modify/delete (including via a spawned shell command to simulate Bash), exit code, and whether to hang. This is the one place where a second Cargo package is justified. It lets tests cover: success, failure, timeout, crash mid-stream, malformed lines, unknown event types, enormous output lines, and cost unknown.

Example fixture (`tests/fixtures/mock/basic.jsonl`):

```jsonl
{"type":"system","subtype":"init","session_id":"mock-1","cwd":"{{cwd}}","tools":["write"]}
{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"write","input":{"path":"hello.txt","content":"hi"}}]}}
{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}
{"type":"system","subtype":"thinking_tokens","estimated_tokens":10}
{"type":"future_event","anything":true}
{"type":"result","subtype":"success","is_error":false,"duration_ms":10,"num_turns":1,"session_id":"mock-1","total_cost_usd":0.0,"usage":{"input_tokens":5,"output_tokens":3}}
```

Real fixtures derived from E1 must be sanitized (paths, tool lists, signatures) before commit.

## Coverage matrix

| Concern | Test |
|---|---|
| Storage consistency | kill during `run.json` write (simulated): old file intact |
| Branch/worktree isolation | two attempts edit same file differently; neither affects the other or the repo |
| Interrupted execution | mock hangs; timeout kills; status `timed_out`; worktree retained |
| Concurrent sessions | two `snapshot` commands at once: lock yields exit 3 for one |
| Checkpoint integrity | snapshot tree hash equals recomputed tree of expected files |
| Replay correctness | not applicable in MVP (no replay) |
| Workspace restoration | byte-identical round trip, executable bit, empty files, unicode paths, spaces in paths, CRLF files |
| User state preservation | index, HEAD, stash, branch list, working tree unchanged after snapshot/race |
| Unknown schema | unknown events/fields accepted |

## Reliability and privacy checklist

- Accidental modification of user files: only `restore --apply`, `guard` (observation), `adopt` (branch) can change anything; tests assert unchanged state elsewhere.
- Uncommitted changes: snapshot captures them; restore takes safety snapshot first.
- Sensitive information: no raw logs by default (`events.jsonl` stores only `{v, seq, kind}` per event); prompts are not stored in `run.json`. Redaction of home paths/secrets and fixture scanning (SMA-048) are planned. There is no CI yet.
- Large binaries: stderr warning for files >= 50 MiB during snapshot.
- Corrupted checkpoints: `doctor` verifies each snapshot's commit and tree and each run base exist with the expected object type, and fails on unreadable snapshot refs or `run.json`.
- Disk growth: `clean` with age filter; docs explain `git gc` and ref retention (refs keep objects alive).
- Concurrent writes: OS-backed repository lock (exit 3 when held); atomic write-temp-rename for `run.json`.
- External side effects: documented not reversible; docs warn about racing agents with real credentials.
- Unexpected termination: recovery table in ARCHITECTURE.md; `doctor --fix`.

## Activity, hooks and retention

- Hook and settings tests use temporary repositories and a temporary `CLAUDE_CONFIG_DIR`; real Claude settings are never touched. Cover status per scope, preview/apply/backup/rollback, global metadata-only delivery, wrong-repository payloads and recording limits (assert absence of secret markers in persisted bytes).
- Lifecycle tests feed sanitized fixtures (start/end, tool pre/post/failure, subagents) in shuffled, duplicated and truncated order; legacy v1 lines must still load.
- Retention tests cover preview mismatch, ownership, linked files, interrupted batches and recovery that never overwrites newer files. Quarantine is Windows/Linux only.
- The activity browser is exercised through `TestBackend` unit tests plus a Linux pseudo-terminal check (live append, click, terminal restore).
- Optional manual checks with a real Claude Code use a localhost stand-in model and temporary HOME; they are not part of the automated suite.
