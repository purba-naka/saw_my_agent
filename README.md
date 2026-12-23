<p align="center">
  <img src="docs/assets/logo.jpeg" alt="saw_my_agent logo: an eye whose iris is a Git branch graph" width="420">
</p>

# saw_my_agent

**See what your coding agent did, review what changed, and undo it.**

`saw-my-agent` is a local, Git-only CLI that sits around agents such as [Claude Code](https://code.claude.com/docs) and [Maki](https://maki.sh/docs/). No server, no database, no account.

![saw-my-agent activity: a session with its changed files, an inline diff and the tool calls, with subagent calls nested under the Agent call](docs/assets/activity.png)

<sub>`saw-my-agent activity` on sample data.</sub>

| You want to | Use |
|---|---|
| See every tool call, its input, status and duration | `activity` |
| See which files changed during a session, with diffs | `activity`, `show` |
| Notice unknown packages and other risky steps an agent took | `activity` (Attention) |
| Undo what an agent did, untracked files included | `guard` + `restore` |
| Try several models on one task and keep the best | `race`, `compare`, `adopt` |

> **Status: experimental (0.7.0).** Tested on Windows and Linux; macOS is unverified. It is not a backup or a sandbox, so keep normal backups.

## Install

Needs Git and a Rust toolchain (tested with 1.96 and 1.99, edition 2024).

```sh
git clone https://github.com/purba-naka/saw_my_agent.git
cd saw_my_agent
cargo install --path . --locked
saw-my-agent doctor    # run inside a Git repository
```

## Quick start

```sh
saw-my-agent hook --install          # once per repository: record Claude Code tool calls
saw-my-agent guard -- claude         # snapshot, run the agent, snapshot again
saw-my-agent activity                # browse calls and changed files (also live, in a second terminal)
saw-my-agent show --patch            # what the last guard session changed
saw-my-agent restore <id>            # preview the undo
saw-my-agent restore <id> --apply    # takes a safety snapshot, then restores
saw-my-agent restore <id> src/a.js web/   # only these files and folders
```

**Using Maki?** `saw-my-agent hook --print-config --maki` prints a small plugin; its first lines say where to save it. Then use `guard -- maki`. Print it again after upgrading.

`guard` prints the snapshot `<id>` when it finishes. It works with any command, for example `guard -- codex`; without a hook the session shows file changes but no tool calls. Inside Claude, interrupt with Esc: Ctrl-C also ends the guard session (the before snapshot still covers you).

## The activity browser

| Key | Action |
|---|---|
| `↑` `↓`, mouse wheel | Move |
| `Enter`, click | Open or close a session, call, file or diff |
| `←` / `→` | Close / open |
| `e` / `c` | Expand all calls / collapse all |
| `/` | Search tool, target or input |
| `Tab`, `m`, `f` | Cycle filters, MCP only, failed only |
| `q` | Quit |

- A **Changes** row lists the files of each guard or race attempt. These are *all* working-tree changes while the command ran, your own edits included; ignored files are not captured.
- An **Attention** row appears when an agent did something that can let foreign code in: a package from Git or another registry, a package that runs a script on install, `curl … | sh`, or a change to files that run by themselves (`.claude/`, `.vscode/tasks.json`, CI). Each finding names the calls or files behind it and what to do. New packages from the usual registry are one line. See [what it cannot see](#attention-limits).
- An **Insights** row lists what is worth a second look (sensitive paths, files outside the checkout, repeated or failing calls, changes without an edit call), each with the calls behind it, plus tool timing and file use. These are observations, not verdicts, and nothing is blocked.
- Subagent calls nest under the `Agent` call that launched them. When that link is unknown they stay flat, marked `↳`.
- Plain text and JSON: `activity --text [--expand]`, add `--changes` for files and patches or `--attention` for the findings above, or use `--json`.

### Attention limits

- It works offline and **does not look up known vulnerabilities (CVE)**. No finding does not mean safe.
- It tells you afterwards: an install script has already run, and `restore` cannot take back stolen credentials. To stop bad packages before they install, use a tool such as [Safe Chain](https://github.com/AikidoSec/safe-chain), [Supply Chain Firewall](https://github.com/DataDog/supply-chain-firewall) or [Socket Firewall](https://github.com/SocketDev/sfw-free).
- npm, Python (pip, uv) and Cargo are read. Lockfiles of pnpm, yarn, bun and Poetry are not, and the report says so.
- Use `guard`: without it only the commands are known, not what was really installed.
- Commands are read, not run: variables, script files and code inside a heredoc are not followed. npm `overrides` are not read. Files inside `node_modules` or a virtual environment are counted, not read.
- Findings hide passwords and tokens in addresses. The recorded call below a finding is shown as it was, like everywhere in `activity`.

## Supported agents

| | Claude Code | Maki | Any other command |
|---|---|---|---|
| File changes and undo (`guard`) | yes | yes | yes |
| Live tool calls (`activity`) | hook | plugin | no |
| Calls made by subagents | yes | in `race` only | no |
| `race` | yes | yes | no |
| `race --permission-mode` | yes | no, uses its `permissions.toml` | – |
| Tokens and subagents in `compare` | yes | yes | – |
| Cost in `compare` | when reported | unknown if the model has no price | – |

Observed with Claude Code 2.1.353 and Maki 0.7.4 on Windows. Maki does not report the calls inside its scripts (`code_execution`), and a background command is recorded only as started; sessions with subagents or scripts say so.

## Race models on one task

```sh
saw-my-agent race --permission-mode auto \
  --prompt "Fix the failing parser test" \
  --agent claude:haiku --agent claude:sonnet \
  --check "npm test"

saw-my-agent compare              # outcome, files, tokens, cost
saw-my-agent adopt <run_id>/1     # creates branch saw/<run_id>-1, not checked out
saw-my-agent clean --apply        # remove finished worktrees (without --apply: preview)
```

Each attempt runs in its own Git worktree from the same starting state, one after another. Review the diff before adopting: an agent can also edit the tests that `--check` runs. Agents: `claude[:model]`, `maki[:model]`.

<details>
<summary><b>Which <code>--permission-mode</code> do I need?</b></summary>

Without one, Claude Code refuses anything that needs approval, so attempts change nothing. Observed with Claude Code 2.1.350 ([mode docs](https://code.claude.com/docs/en/permission-modes)):

| Mode | File edits | Shell commands | Use for |
|---|---|---|---|
| *(none)*, `dontAsk` | refused | refused | read-only questions |
| `acceptEdits` | yes | refused | edit-only tasks, let `--check` run tests |
| `auto` | yes | yes, after classifier review | long tasks, subagents |
| `bypassPermissions` | yes | yes, no review | only fully trusted prompt and repo |

A worktree is **not a sandbox**: with `auto` or `bypassPermissions` the agent can run commands as you, anywhere.

</details>

## Privacy

Logs stay local in `.git/saw/`, but **can contain secrets**.

- Recorded: tool name, input (up to 16 KiB per call), success or failure, duration and error text. Tool results, conversation text and system prompts are not stored, but the error text of a failed call can quote its output.
- Limit it with `SAW_RECORDING_MODE` or one word in `.git/saw/recording-mode`: `off`, `metadata` (no input or error), `preview` (2 KiB), `full`. The stricter setting wins.
- `hook --install` edits `.claude/settings.local.json`, keeping your other settings. `hook --status` checks it and `hook --uninstall --apply` removes it.
- `hook --install --global --apply` covers all your repositories, recording **metadata only**. A repository with its own hook keeps its own setting.
- The Maki plugin records the same fields except error text, for the repository Maki was started in. Print it with `--global` for all repositories, metadata only.
- `activity --storage` shows log sizes; `activity --prune-days 30` previews moving old sessions to quarantine (no disk space is freed).
- Snapshots are Git objects under `refs/saw/`, so untracked secrets and large files end up in local Git storage.

## Safety

- Your index, HEAD, branches and stash are untouched, except where you ask (`restore --apply`, `adopt` creates a branch, plus whatever your guarded command does).
- `restore` and `clean` are dry runs until `--apply`. Restore keeps files missing from the target unless you pass `--delete-new`, which needs the full snapshot ID and `--expected-tree` from the preview; the preview prints the whole command.
- `restore <id> <paths>` leaves everything else alone. Paths start in the folder you are in; a folder takes along what is below it. One path with nothing to restore stops the whole command. A rename is one file gone and one new, so name both. Restoring a manifest without its lockfile can leave the two out of step.
- Restore is not atomic across files. If it stops partway, run `doctor`, then `recover` (preview), then `recover --apply`. Don't delete `.git/saw/restore.pending`.
- Timeouts and Ctrl-C stop the whole process tree of agents, setup and check commands.

## Commands

| Command | Purpose |
|---|---|
| `init`, `doctor [--fix]` | Set up state; check Git, snapshots and interrupted runs |
| `guard [--timeout s] -- <cmd...>` | Snapshot, run, snapshot, summarise |
| `activity [session]` | Browse calls and changes (`--text`, `--expand`, `--changes`, `--insights`, `--attention`) |
| `hook` | `--install`, `--uninstall`, `--status`, `--print-config`, `--maki`, `--global`, `--apply` |
| `show [id]`, `diff <a> [b]`, `log [--runs]` | Inspect snapshots and runs |
| `snapshot [-m msg]` | Take a snapshot by hand |
| `restore <id> [paths]`, `recover` | Return to a snapshot, or only some files; roll back a partial restore |
| `race`, `compare`, `adopt` | Run, compare and adopt agent attempts |
| `clean [--runs] [--older-than 30d]` | Remove finished worktrees or run records |

`--json` gives machine-readable output (`--json-envelope` adds a schema version). Run `saw-my-agent <command> --help` for all options.

<details>
<summary><b>Exit codes</b></summary>

`0` success · `1` operational error · `2` usage or environment error · `3` repository locked · `70` internal `guard` failure (names the recovery snapshot) · `124` timeout · `130` cancelled. `guard` otherwise exits with your command's code.

</details>

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test -- --test-threads=1
```

Tests need no network or API keys. See [Testing](docs/TESTING.md) and [CONTRIBUTING.md](CONTRIBUTING.md).

**Docs:** [Architecture](docs/ARCHITECTURE.md) · [Data model](docs/DATA_MODEL.md) · [CLI design](docs/CLI_DESIGN.md) · [Agent integrations](docs/INTEGRATIONS.md) · [Decision records](docs/adr/). IDs such as `E1` or `SMA-001` in these refer to unpublished maintainer notes.

## License

[Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option. Contributions are dual licensed the same way, without additional terms.
