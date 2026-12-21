<p align="center">
  <img src="docs/assets/logo.jpeg" alt="saw_my_agent logo: an eye whose iris is a Git branch graph" width="560">
</p>

# saw_my_agent

Run coding agents safely, then compare their results fairly.

`saw-my-agent` is a local, Git-only CLI that sits around agents such as [Claude Code](https://code.claude.com/docs):

- **guard**: snapshot your working tree (including untracked files), run any command or agent in place, show what changed, and restore if you don't like it.
- **race**: run the same prompt with several agent/model configs, each in its own Git worktree from the same starting state, run your check command, and compare outcome, files changed, tokens and cost.
- **adopt**: turn the winning attempt into a branch without touching your checkout.

It never modifies your index, HEAD, branches or stash except where you ask it to (`restore --apply`, `adopt` creates a branch, and whatever the command you run under `guard` does).

> **Status: experimental (0.1.0).** Tested on Windows and Linux; macOS is unverified. Read [Safety notes](#safety-notes) before using it on a project you care about, and keep normal backups.

## Install

Requires Git and a Rust toolchain (tested with Rust 1.96 and 1.99, edition 2024).

```sh
git clone https://github.com/purba-naka/saw_my_agent.git
cd saw_my_agent
cargo install --path . --locked
saw-my-agent doctor        # run inside a Git repository
```

## Quick start

### Guard a single agent session

```sh
saw-my-agent guard -- claude -p "Create hello.txt containing hi" --permission-mode acceptEdits
# guard: before snap 79d3c41  after snap b01c243
# changed: 0 modified, 1 created, 0 deleted (command exit 0)
#   A  hello.txt
# preview undo: saw-my-agent restore 79d3c41

saw-my-agent show                       # what the last guard session changed
saw-my-agent show --patch               # ...including the content, line by line
saw-my-agent restore 79d3c41            # dry run: shows what would change
saw-my-agent restore 79d3c41 --apply    # takes a safety snapshot, then restores
```

`guard` also works around an interactive session: `saw-my-agent guard -- claude`, then `/exit` when done and run `saw-my-agent show`. Inside the session, interrupt Claude with Esc, not Ctrl-C: Ctrl-C reaches `saw-my-agent` too and ends the whole session (your changes stay covered by the before snapshot).

You can also take snapshots by hand: `saw-my-agent snapshot -m "before agent"`, `saw-my-agent log`, `saw-my-agent show <id>`, `saw-my-agent diff <id>`.

### Race two models on the same task

```sh
saw-my-agent race --permission-mode auto \
  --prompt "Fix the failing parser test" \
  --agent claude:haiku --agent claude:sonnet \
  --check "npm test"
# r.../1  claude:haiku   completed  check=PASS  1 files  tokens=8/7863 (+202167 cached)  cost=$0.013562  41182ms
# r.../2  claude:sonnet  completed  check=PASS  1 files  tokens=5/2628 (+139820 cached)  cost=$0.178008  20398ms

saw-my-agent compare              # show the latest run again
saw-my-agent adopt <run_id>/1     # creates branch saw/<run_id>-1, not checked out
saw-my-agent clean                # preview which worktrees can be removed
saw-my-agent clean --apply
```

Attempts run one after another (not in parallel), each in a detached worktree under the system temp directory. Worktrees are kept for review until you run `clean`.

## Using it with Claude Code

`race` runs agents non-interactively (`claude --print --output-format stream-json --verbose [--model M] -- <prompt>`). With no permission mode, Claude Code refuses anything that needs approval, so attempts change nothing. Pass `--permission-mode`; it is forwarded to the agent as-is (letters only, so it can't be read as another flag).

Observed in our runs with Claude Code 2.1.350 (mode semantics: [permission modes](https://code.claude.com/docs/en/permission-modes)):

| `--permission-mode` | File edits | Agent runs shell commands | Good for |
|---|---|---|---|
| *(none)* | refused | refused | nothing useful |
| `acceptEdits` | yes | refused | edit-only tasks; let `--check` run the tests |
| `dontAsk` | refused | refused | read-only questions |
| `auto` | yes | yes, after Claude's classifier review | long tasks and subagents |
| `bypassPermissions` | yes | yes, no review | only when you fully trust the prompt and repository |

Notes:

- A worktree is **not a sandbox**. With `auto` or `bypassPermissions` the agent can run commands as you, anywhere.
- If an agent reports refused tools, the report shows `denied=N` and a warning.
- Token counts are session totals including subagents; `subagents=N` shows how many the agent started. Cost is what the agent reports; unknown values are shown as `?` / `unknown`, never as 0.
- The check runs on the tree the agent changed. An agent can edit the tests themselves, so review the diff of test files before you `adopt`.
- `maki[:model]` is also supported. Its permission modes are untested.

## Commands

| Command | Purpose |
|---|---|
| `init` | Create the state directory `.git/saw/` |
| `doctor [--fix]` | Check Git, the repository, interrupted runs and the integrity of stored snapshots and runs |
| `snapshot [-m msg]` | Capture the working tree, including untracked files, as Git objects |
| `log [-n N] [--runs]` | List snapshots or race runs, newest first |
| `activity [session] [--text [--expand]] [--changes]` | Browse every tool call agents made and the files each session changed (interactive; `--text` for plain output) |
| `activity --storage \| --prune-days N [--apply --expected T] \| --recover-prune` | Hook log sizes; preview or quarantine old closed sessions; roll back an interrupted quarantine |
| `hook [--install \| --uninstall [--apply] \| --status \| --print-config] [--global]` | Record Claude Code activity (called by Claude Code); install, check or remove the hook per repository or for all repositories |
| `show [--patch]` | What the last guard session changed (add `--patch` for the content) |
| `show <id>` / `diff <a> [<b>]` | Inspect a snapshot or compare two |
| `restore <id> [--apply]` | Make the working tree match a snapshot (dry run by default) |
| `recover [--apply]` | Roll back a restore that stopped partway |
| `guard [--timeout s] -- <cmd...>` | Snapshot, run a command in place, snapshot again, summarise |
| `race --prompt ... --agent ... [--check] [--setup] [--timeout] [--permission-mode]` | Run agents in separate worktrees and compare |
| `compare [<run_id>]` | Show a race report |
| `adopt <run_id>/<n> [--branch name]` | Create a branch from one attempt |
| `clean [--runs] [--older-than 30d] [--apply]` | Remove finished race worktrees or run records (dry run by default) |

Agent specs: `claude[:model]`, `maki[:model]`, and the built-in `mock:pass` / `mock:fail` used by the test suite. Run `saw-my-agent <command> --help` for every option.

## See what the agent did

`saw-my-agent activity` opens an interactive browser of every tool call an agent made: the tool (MCP tools show their server), the full input, whether it succeeded, how long it took, and subagent calls nested under the Agent call that launched them. Rows open and close like a drop-down.

Run the agent under `guard` and each session also shows what changed: a `Changes` row lists the files, and Enter on a file shows its diff. These are the working tree's changes while the guarded command ran (your own edits included). Sessions that did not run under `guard` say so instead of guessing. `guard` runs without the hook (for example `guard -- codex`) appear as their own sessions.

```sh
saw-my-agent hook --install     # once per repository: record interactive Claude Code sessions
saw-my-agent activity           # browse (Enter opens, / filters, m = MCP only, f = failed only, q quits)
saw-my-agent activity --text --expand   # the same as plain text, e.g. for a pager or a file
saw-my-agent activity --text --changes --expand <session>   # calls, changed files and their patches
```

- **Races** record their attempts automatically (read from the agent's stream). **Interactive sessions** (`claude`, `guard -- claude`) are recorded through a Claude Code hook; `hook --install` adds it to `.claude/settings.local.json` (your personal, not-shared project settings) and keeps your other settings. Use `hook --print-config` to add it by hand. Preview removal with `saw-my-agent hook --uninstall`, then add `--apply` to remove the standard local hooks. Existing settings are backed up before replacement; keep the backup private.
- Stored under `.git/saw/`: `activity/<session>.jsonl` and `runs/<id>/<n>/activity.jsonl`. **By default, local hooks and races keep tool input** (a command line, file content being written, up to 16 KiB per call), so it can contain secrets. Tool *output* and conversation text are never stored. Files are capped at 16 MiB. `clean --runs` removes a run's activity. Use `activity --storage` to inspect hook logs. `activity --prune-days 30` previews quarantine of eligible closed sessions. Quarantine retains the original files and does not free disk space.
- Optional: preview `saw-my-agent hook --install --global`, then repeat with `--apply` to enable metadata-only hooks for Git repositories in Claude user settings. `hook --status` checks both scopes. Local hooks take precedence and can still record input. Set repository mode to `off` to exclude it. Preview removal with `hook --uninstall --global`, then add `--apply`.
- To limit new recordings, set `$env:SAW_RECORDING_MODE = 'metadata'` in PowerShell before starting Claude or a race. For a persistent repository limit, put one word in `<git-common-dir>/saw/recording-mode` (UTF-8): `off`, `metadata`, `preview` (2 KiB), or `full`. The stricter limit wins. Invalid settings disable activity. Only `full` retains failure text. Previews can contain secrets. This does not remove old records or disable snapshots and race metrics.
- The hook is silent, never blocks or fails the agent, and does not take the repository lock, so it works while `guard` is running.

## Terminal output

In a terminal, `log`, `doctor` and race reports are shown as aligned tables, with colour for statuses and for added (green), modified (yellow) and deleted (red) files. When output is piped or redirected it stays plain text, and `--json` is unchanged. Set `NO_COLOR=1` to turn colour off.

## Exit codes and JSON

| Code | Meaning |
|---|---|
| 0 | success |
| 1 | operational error (Git failure, corrupt record, partial `clean`, race attempt not completed) |
| 2 | usage or environment error, including a failing `doctor` check or running outside a Git repository |
| 3 | lock held by another `saw-my-agent` process |
| 70 | internal `guard` failure (the message names the recovery snapshot) |
| 124 | timeout |
| 130 | cancelled (Ctrl-C) |

`guard` otherwise exits with the wrapped command's code. `--json` prints machine-readable output; add `--json-envelope` for `{"schema_version": 1, "data": ...}`. With `guard --json` the command's own stdout goes to stderr so stdout stays one JSON document.

## Safety notes

**Snapshots**
- Snapshots are stored as ordinary Git objects and refs under `refs/saw/` in your repository, and bypass Git filters (including LFS). Large files and secrets in untracked files end up in local Git storage. Files of 50 MiB or more trigger a warning.
- Ignored files are not captured. This tool is not a backup.

**Restore**
- Restore keeps files that are absent from the target unless you pass `--delete-new`. Deleting requires the **full snapshot ID** and `--expected-tree <id>` copied from the preview, so the plan you reviewed is the one that runs.
- Restore takes a safety snapshot first and writes through a directory handle opened on the repository root. Writes are not atomic across files.
- If a restore stops partway, stop other writers and run `saw-my-agent doctor`, then `saw-my-agent recover` to review the rollback, then `saw-my-agent recover --apply`. Do not delete `.git/saw/restore.pending` to get past the checks.

**Processes**
- Agents, setup and check commands run in a Windows Job Object or a Unix process group. Timeouts and Ctrl-C stop the whole tree, including commands an agent or its subagents started.
- Raw agent output, prompts and conversation text are not stored. The run record keeps event kinds, counts, tokens, cost and a validated session id. The activity log (above) additionally keeps tool inputs.
- On Windows, `--setup`/`--check` ignore look-alike files in the worktree (such as `node.cmd` or `test.js`). Use an explicit path like `.\scripts\check.cmd` to run a repository script.

**Cleanup**
- `clean` only removes finished worktrees it can prove it created. Crashed or unverifiable ones are kept for you to inspect.
- `clean --runs` deletes run records and their evidence refs, after which a run can no longer be compared or adopted. Snapshots are never removed by `clean`.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test -- --test-threads=1
```

Tests need no network or API keys and run in temporary repositories. Some tests run `doctor`, which probes the `claude` and `maki` executables; see `docs/TESTING.md` for running those with a restricted `PATH`, for the Linux Docker setup, and for the timing-sensitive tests. Contributor conventions are in `AGENTS.md` and `CONTRIBUTING.md`.

## Docs

- [Architecture](docs/ARCHITECTURE.md): modules, flows, on-disk layout and safety invariants
- [Data model](docs/DATA_MODEL.md): snapshots, runs, attempts and metrics
- [CLI design](docs/CLI_DESIGN.md): every command, flag and exit code
- [Agent integrations](docs/INTEGRATIONS.md): how agents are invoked and parsed
- [Testing](docs/TESTING.md): test strategy and how to run the suites
- [Architecture decision records](docs/adr/)

Experiment IDs (such as E1 or E13) and task IDs (`SMA-xxx`) mentioned in these documents refer to the maintainer's internal notes, which are not published.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or https://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or https://opensource.org/licenses/MIT)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
