# Architecture

Status: draft v1, updated to match the current source. Simplest design that satisfies the MVP.

## Decisions at a glance

| Question | Choice | Why | Revisit when |
|---|---|---|---|
| Packaging | Single Cargo package (lib + bin) | Simplest for a beginner; lib enables tests | Second consumer of the lib appears |
| Sync vs async | Synchronous, `std::process` + `std::thread`; race attempts run sequentially | Work is subprocess-bound, N is small; no runtime to learn | Need hundreds of concurrent streams or a server |
| Git access | Shell out to `git` CLI | Documented, stable plumbing; identical behavior to the user's Git; no libgit2 build pain on Windows | Perf profile shows process spawn dominates, or need git without a git binary |
| Snapshot storage | Git objects + `refs/saw/*` | Dedup, compression, integrity for free; no custom VCS | Repos where Git object growth is unacceptable |
| Metadata storage | JSON files under `.git/saw/` | Inspectable, no schema migrations, atomic via write-temp+rename | Need cross-run queries at scale |
| Event storage | `events.jsonl` per run (append-only) | Matches agent output, crash-tolerant | Same as above |
| Full vs incremental | Git handles it (content-addressed) | n/a | n/a |
| Terminal UI | Ratatui for `activity` only | Inspect recorded calls | Text fallback |
| Agent protocol | Subprocess + stream-json over stdout | Only mechanism verified (E1) | ACP/JSON-RPC adapter when needed |
| Process control | `process::Managed` for every child (git, agents, setup/check, guard, doctor probes) | One place for timeouts, cancellation and tree termination | n/a |

Delayed abstractions: there is no `Agent` trait yet; `runner` handles `claude`, `maki` and the built-in `mock:pass`/`mock:fail` specs directly. No plugin system, no generic storage trait, no event bus.

Modules (`src/lib.rs`): `activity`, `attention`, `changes`, `cli`, `commands`, `diff`, `doctor`, `error`, `git`, `guard`, `insights`, `lock`, `process`, `race`, `restore`, `retention` (private), `runner` (private), `snapshot`, `store`, `style`, `timefmt`, `tui`, `workspace`. `changes` turns a session into read-only file diffs between saw snapshots. `attention` finds new packages and other risky supply-chain steps from recorded commands and from manifests before and after (offline, ADR 0011). `insights` derives observations, tool timing and file use from a session and those diffs; it runs no git or model and only reads the file system to resolve links. `git` builds every git invocation (`Repo.git` is private, exposed via `Repo::git()`); `process` performs all spawning. Larger modules keep their root in `src/foo.rs` and their parts in `src/foo/` (no file over 500 lines, checked by `tests/file_size.rs`).

## 1. System architecture

```mermaid
flowchart TB
  user([User]) --> cli[CLI: clap]
  cli --> cmds[commands module]
  cmds --> snap[snapshot / restore / diff]
  cmds --> race[race: run, compare, adopt, clean runs]
  cmds --> guard[guard]
  cmds --> doc[doctor]
  race --> ws[workspace: worktree registry]
  race --> run[runner: agents, setup, check]
  snap --> git[git module]
  ws --> git
  run --> proc[process: Managed]
  git --> proc
  guard --> proc
  race --> store[(store: .git/saw)]
  git --> repo[(repo objects + refs/saw)]
```

## 2. Agent integration flow

```mermaid
sequenceDiagram
  participant U as User
  participant S as saw-my-agent
  participant G as git
  participant A as agent CLI (claude / maki / mock)
  U->>S: race --agent X --agent Y --check CMD
  S->>G: snapshot dirty tree (temp index) -> refs/saw/runs/id/base
  loop each agent config, sequentially
    S->>G: worktree add --detach base (in system temp dir)
    S->>S: run setup in worktree
    S->>G: baseline snapshot -> refs/saw/runs/id/baselines/n
    S->>A: spawn headless, cwd=worktree
    A-->>S: stream-json lines
    S->>S: keep only {v, seq, kind} per event in events.jsonl
    A-->>S: exit + result event
    S->>G: snapshot worktree result -> refs/saw/runs/id/n
    S->>S: run check in worktree
  end
  S->>U: comparison report
```

## 3. Snapshot (checkpoint) lifecycle

```mermaid
stateDiagram-v2
  [*] --> Creating: snapshot
  Creating --> Committed: snapshot ref + refs/saw/latest updated atomically
  Creating --> Failed: any git error (temp index removed)
  Committed --> Referenced: listed in log
  Referenced --> Restored: restore --apply (safety snapshot first)
  Failed --> [*]
```

## 4. Race / branch creation

```mermaid
flowchart LR
  base[Snapshot S0] --> w1[worktree run-1]
  base --> w2[worktree run-2]
  w1 --> r1[result commit refs/saw/runs/id/1]
  w2 --> r2[result commit refs/saw/runs/id/2]
  r2 -->|adopt, needs base/baseline/result refs| br[git branch saw/id-n]
```

## 5. Workspace restoration

```mermaid
flowchart TD
  a["restore SNAPSHOT [paths]"] --> b[compute plan: files to overwrite/delete/create]
  b --> c{--apply?}
  c -- no --> d[print plan, exit 0]
  c -- yes --> e[take safety snapshot of current tree, write restore.pending journal]
  e --> f[stage outside working tree, apply file by file via cap-std root handle]
  f --> g{error?}
  g -- yes --> h[stop; doctor + recover --apply roll back to safety snapshot]
  g -- no --> i[verify restored files against snapshot tree]
```

## 6. Event recording

```mermaid
flowchart LR
  proc[agent stdout line] --> parse[parse JSON, tolerant]
  parse --> norm[map to kind: session_started, text, tool_call, tool_result, result]
  norm --> app[append v, seq, kind to events.jsonl]
  parse --> met[metrics: tokens, cost, session_id]
  parse --> drop[lines over 1 MiB or invalid JSON: dropped_events += 1; unknown types skipped]
```

## 7. Storage relationships

```mermaid
erDiagram
  REPO ||--o{ SNAPSHOT : "refs/saw/snapshots"
  REPO ||--o{ RUN : ".git/saw/runs"
  RUN ||--o{ ATTEMPT : contains
  ATTEMPT ||--|| EVENTS : "events.jsonl"
  ATTEMPT ||--o| RESULT_COMMIT : "refs/saw/runs/id/n"
  RUN }o--|| SNAPSHOT : "base"
  ATTEMPT ||--o| CHECK_RESULT : has
```

## Layout on disk

```
<git-common-dir>/saw/
  lock                         # advisory lock file
  restore.pending              # restore journal while an apply is unfinished
  tmp-index-*/                 # temporary snapshot indexes (doctor --fix removes app-owned ones)
  worktrees/                   # worktree registry entries (schema v2)
  runs/<run_id>/run.json       # Run (schema_version 1) with attempts
  runs/<run_id>/<n>/events.jsonl
  runs/<run_id>/cleanup.json   # resumable marker while `clean --runs` deletes a run
refs/saw/latest
refs/saw/snapshots/<id>
refs/saw/runs/<run_id>/base
refs/saw/runs/<run_id>/baselines/<n>
refs/saw/runs/<run_id>/<n>
<system temp dir>/saw-<run_id>-<n>/   # race worktree; Git admin dir holds saw-owner.json
```

Rationale: nothing is written into the user's working tree. Everything is under `.git` or the system temp directory. Worktrees live outside the repo to avoid agents seeing `.git` internals. `run_id` is `r<nanoseconds since epoch>`.

## Critical invariants

1. Never modify the user's index, HEAD, branches, stash, or working tree except via `restore --apply` or `guard` (observed only) and `adopt` (creates a branch only). Explicit `hook --install` or `hook --uninstall --apply` updates `.claude/settings.local.json`. Global hook management writes Claude user settings only with explicit `--global` and `--apply`.
2. Snapshots use a temporary index (`GIT_INDEX_FILE`), always removed, and fixed author/committer env so user git config is not required. File content is read through `cap-std` handles and written with `git fast-import` blob batches (at most 1024 files / 4 MiB per batch); large files use `hash-object`.
3. Every destructive path takes a safety snapshot first and prints its id.
4. Store writes are atomic: write temp file, fsync, rename. `events.jsonl` is append-only and tolerant of a truncated last line.
5. Unknown values are represented as `None`/`unknown`, never as zero.
6. Only one `saw-my-agent` mutating command per repo at a time (OS file lock on `.git/saw/lock`, released when the process exits). Runtime hooks append activity without this lock so they can run during `guard`.
7. No raw agent output is persisted (there is no `--keep-raw` option yet); agent stderr is discarded.
8. Git diagnostics in errors are sanitized (control characters escaped) and capped at 4 KiB.

## Failure modes and recovery

| Failure | Detection | Recovery |
|---|---|---|
| Process killed mid-snapshot | Leftover `tmp-index-*`; no ref | `doctor` reports it; `doctor --fix` removes only app-owned shapes, under the lock; refs are only written last |
| Process killed mid-run | Attempt status stays `interrupted` (pre-written); registry entry still active | `doctor` warns; worktree retained; `clean` refuses active entries |
| Agent hangs | `--timeout` / per-stage defaults (600/900/300 s) | Terminate process tree (Windows Job Object, Unix process group), exit 124 |
| Ctrl-C | Scoped cancellation tokens | Children terminated, exit 130 |
| Agent output schema changes | Parser sees unknown shape | Unknown event types are skipped (not recorded, not an error); run still compares by check/diff |
| Disk full | IO errors | Fail the command, no partial refs; report |
| Corrupt `run.json` | JSON parse error | `log --runs` lists it as unreadable; `doctor` reports Fail; refs/snapshots remain valid |
| Unreadable snapshot ref | Ref does not resolve to a readable commit | `log` skips it; error if `refs/saw/latest` points at it; `doctor` reports it |
| Restore failure midway | `restore.pending` journal left | `doctor`, then `recover` (dry run) and `recover --apply` |
| Concurrent user edits during guard | Tree differs between before/after for reasons not from the command | Documented limitation: guard cannot distinguish user from agent edits in the same directory |
| Large binary files | Size scan in snapshot | Warn at >= 50 MiB (fixed); no skip option |
| Windows long paths | `doctor` checks `core.longpaths` | Git plumbing runs with `core.longpaths=true`; doctor warns if the user config lacks it |

## What can and cannot be guaranteed

- Restorable exactly: tracked and untracked non-ignored files in the repo at snapshot time (content and mode as Git represents them).
- Not captured: ignored files, files outside the repo, running processes, databases, network side effects, environment variables, agent session memory.
- Reconstructed only: nothing in MVP.
- Irreversible: external side effects (network calls, pushed commits, installed global packages).
