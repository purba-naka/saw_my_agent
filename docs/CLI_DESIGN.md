# CLI Design

Binary: `saw-my-agent` (alias `sma` is a possible later addition). Global flags: `--json` (machine output), `--json-envelope`, `--repo <path>`. Planned, not yet implemented: `-q/--quiet`, `-v/--verbose`.

Flags marked *planned* below are design intent only; the parser rejects them today. `saw-my-agent <command> --help` is authoritative.

Command set was reduced from the initial TimeFork proposal. Dropped for MVP: `record`, `import`, `branch`, `fork`, `checkout`, `resume`, `replay`, `compare` of branches (replaced by run-based `compare`). `checkpoint` became `snapshot`.

## Config: `saw.toml` (planned, not yet implemented)

No config file is read today (the `toml` crate is not a dependency); all settings come from flags. The sketch below is design intent only.

```toml
# saw.toml
[defaults]
check = "cargo test"
setup = ""                 # run in each worktree before the agent, e.g. "npm ci"
timeout_secs = 900
max_output_bytes = 4096    # per event field kept in events.jsonl
worktree_dir = ""          # empty = per-OS user data dir

[snapshot]
warn_file_size_mb = 25

[agents.claude-haiku]
kind = "claude"
model = "haiku"
extra_args = ["--permission-mode", "acceptEdits"]

[agents.maki-default]
kind = "maki"
extra_args = ["--yolo"]
```

Agents are referenced inline as `--agent <kind>[:<model>]`; accepted kinds today are `claude`, `maki`, and the test-only `mock:pass`/`mock:fail` (`src/runner.rs` `validate`). Named agents (`--agent claude-haiku`) are planned with `saw.toml`. Permission-bypass flags are never added silently; they come only from `extra_args` the user wrote.

## MVP commands

### init
- Purpose: verify git repo, create `.git/saw/` (writing a sample `saw.toml` is planned, not yet implemented).
- Syntax: `saw-my-agent init` (planned, not yet implemented: `--write-config`)
- Output: `Initialized saw-my-agent in <repo>/.git/saw`; with `--json`, `{ "schema_version": 1, "state_dir": ... }`.
- Errors: not a git repo (exit 2); git missing (exit 2).
- FS changes: `.git/saw/` (writing `saw.toml` is planned). Session changes: none.

### doctor
- Purpose: check environment and repository health.
- Syntax: `saw-my-agent doctor [--fix]`
- Exit: 0 when no check is `fail`; 2 (environment error) otherwise. Outside a Git repository the `repository` check is `fail`, so doctor exits 2.
- Checks (`src/doctor.rs`): `git` version, `claude`/`maki` presence and version, `repository`, `core.autocrlf`, `core.longpaths` (Windows), `lock`, `temp indexes`, `snapshots` (each snapshot commit and tree, plus each run base, must exist with the right object type; unreadable snapshot refs fail), `runs` (unreadable `run.json` reported), `restore` (interrupted restore journal), `worktrees` (interrupted/active registrations). Each check is `ok`, `warn` or `fail`. A check for ignored dependency folders without `setup` is planned, not implemented.
- Output: one line per check, `<name> <level> <detail>`; `--json` prints the check list.
- FS changes: none unless `--fix`, which, under the repository lock, removes only temporary index files matching the tool's own naming shapes; anything else is reported, not removed.

### snapshot
- Syntax: `saw-my-agent snapshot [-m <message>]`
- Output: the new snapshot id and summary (see `saw-my-agent snapshot` for the exact format).
- Warns on stderr for each file >= 50 MiB (`LARGE_FILE_WARN_BYTES`), since it is stored in `.git/objects`.
- Errors: not a repo; git failure (temp index removed, no ref written); lock held (exit 3).
- FS changes: new Git objects; the snapshot ref and the latest pointer are published together (atomic ref update) so a failure leaves neither; nothing in the working tree.

### guard
- Purpose: run any command in place with before/after snapshots.
- Syntax: `saw-my-agent guard [--timeout <s>] -- <command...>` (summary goes to stderr so the command's stdout stays clean; with `--json` the report is the only stdout content and the wrapped command's stdout is redirected to stderr; internal guard failures exit 70 and name the recovery snapshot)
- Example: `saw-my-agent guard -- claude -p "refactor utils"`
- Output:
```
before  snap 7f3a9c1
... command output passes through ...
after   snap b21e4d0
changed: 4 modified, 2 created, 1 deleted
  D  scripts/old.sh
  M  src/lib.rs
undo:   saw-my-agent restore 7f3a9c1 --apply
```
- Exit code: that of the wrapped command; 124 on `--timeout`; 130 on Ctrl-C; 70 when guard itself fails (e.g. the after-snapshot).
- FS changes: snapshots only. Limitation: edits you make concurrently are indistinguishable from the agent's.

### log
- Syntax: `saw-my-agent log [--runs] [-n N]` (`N` >= 1, default 20; `-n 0` is a usage error, exit 2). Planned, not yet implemented: `--snapshots`.
- Output: snapshots newest first (committer time parsed from the commit ident; unreadable refs are skipped), or with `--runs` every run newest first, where a corrupt/unreadable `run.json` is listed as such.

### show
- Syntax: `saw-my-agent show [<id>] [--patch]`.
- Without an id: the last guard session. Prints start and end time, duration, the files changed between the guard's before and after snapshots, and the undo command. If the last session did not finish (no after snapshot), prints its recovery snapshot instead. "No guard session yet" when there is none. Read-only.
- With an id (snapshot id/prefix): snapshot id, tree, created time, message, and files changed vs current HEAD. (Showing a run or `run/n` is planned; use `compare` for runs.)
- `--patch` adds the unified diff (`git diff --no-ext-diff --no-textconv --no-color`). Control characters in file contents are escaped (e.g. `\u{1b}`) and output is capped at 1 MiB.
- Sessions are found from snapshot messages: `guard before` and `guard after <before-id>`. Older after snapshots without the id pair with the nearest older before.
- JSON: `{session: {before, after|null}, changes, patch|null}` without an id; `{snapshot, vs_head, patch|null}` with an id.

### diff
- Syntax: `saw-my-agent diff <a> [<b>]` (b defaults to working tree). Planned, not yet implemented: `--stat`.
- Purpose: show changes between snapshots/attempt results using `git diff` on the commits.

### restore
- Syntax: `saw-my-agent restore <snapshot> [<path>...] [--apply] [--delete-new] [--expected-tree <oid>]`
- Default: print plan (files to overwrite, create, delete) and exit 0 without changes.
- With `--apply`: safety snapshot, then apply. Files created after the snapshot (present now, absent in the snapshot) are deleted only when `--delete-new` is passed; otherwise they are listed and kept. Files that exist on disk but are ignored by git are never overwritten (reported as skipped). Symlinks and submodule entries are skipped.
- `--delete-new` requires the full snapshot id (not a prefix or `latest`) and `--expected-tree <oid>` equal to the current-tree id printed by the preview; otherwise usage error (exit 2). This binds deletion to the reviewed plan.
- With paths, only those files and folders (ADR 0012). A path is relative to the current folder (or `--repo`), or absolute; no patterns. Usage error (exit 2), before anything is written, for a path outside the repository or in `.git`, one with nothing to restore, and one whose folder is now a file that was not chosen. The preview ends with the command that applies it, spelled so that bash and PowerShell read it alike; no command is printed for a name where they would not (a quote, a leading dash). `--json`: the plan has `paths` (from the top of the repository; `.` is everything) when some were given, and the report `other_changes` when paths that restore did not write differ afterwards: something else wrote them, or a restored `.gitignore` hides or shows them. `verified` then speaks for the chosen paths.
- Skipped with a reason: a file where a folder is now, one below a file that Git ignores, and a name that differs only in case from another changed file when the disk makes them the same file.
- Without `--delete-new`, a restore that needs a folder where a new file is kept is refused before anything is written.
- Apply stages files outside the worktree; staging on a different filesystem from the worktree is rejected.
- Errors: conflicts, IO errors (prints safety snapshot id). An interrupted apply is handled by `recover`.
- Expected FS change: working tree files only; never ignored files.

### recover
- Syntax: `saw-my-agent recover [--apply]`
- Previews (default) or applies the rollback of an interrupted `restore --apply` from its journal. Conflicting edits are not overwritten (`Recovery conflict`). When a restored `.gitignore` shows something no snapshot can hold (a nested repository, a link), there is no preview: `--apply` puts back the earlier `.gitignore` first and then the rest.

### race
- Syntax: `saw-my-agent race --prompt <text|@file> --agent <spec>... [--check <cmd>] [--setup <cmd>] [--timeout <s>] [--permission-mode <mode>]`. Planned, not yet implemented: `--keep-raw`, `--keep-worktrees`, `--fail-on-check`.
- Example:
```
saw-my-agent race --prompt "Fix the failing parser test" \
  --agent claude:haiku --agent maki:sonnet --check "cargo test"
```
- Attempts run sequentially (not in parallel), each in its own worktree under the system temp dir.
- Real agents run non-interactively (`--print --output-format stream-json --verbose`). Without `--permission-mode`, Claude Code refuses edit/Bash tools in that mode, so attempts finish with 0 files (verified with Claude Code 2.1.350). `--permission-mode <mode>` is forwarded verbatim as `--permission-mode` to Claude Code (ignored for `mock:*`). Maki 0.7.4 refuses the flag with `--print`, so a race that combines it with a `maki` agent is a usage error (exit 2, nothing started); Maki applies its own `permissions.toml`. The agent validates the value (Claude: acceptEdits, auto, bypassPermissions, manual, dontAsk, plan). The value must be 1-32 ASCII letters, so it can never be read as another flag (usage error, exit 2, before anything starts). Attempts whose result event reports permission denials print a warning and show `denied=N`. Verified with Claude Code (E17): `acceptEdits` allows file edits but refuses the agent's own shell commands (e.g. running tests); `bypassPermissions` allows both, but the worktree is not a sandbox, so the agent can then run any command as you. Observed with Claude Code 2.1.350 (E17, E18; semantics: code.claude.com/docs/en/permission-modes):

| Mode | File edits | Agent's own shell commands | Notes |
|---|---|---|---|
| none (Manual) | refused | refused | attempts change nothing |
| `acceptEdits` | allowed | refused | use `--check` to run tests |
| `dontAsk` | refused | refused | only reads and pre-approved tools |
| `auto` | allowed | allowed after classifier review | worked for a 3-minute multi-step task and for subagents |
| `bypassPermissions` | allowed | allowed | no review; not a sandbox |

- On Windows, `--setup`/`--check` run through `cmd.exe` with `NoDefaultCurrentDirectoryInExePath=1`, so files in the worktree such as `node.cmd` or `test.js` cannot replace the commands you name. Use an explicit path (e.g. `.\scripts\check.cmd`) to run a repository script.
- Token counts are session totals including subagents (`modelUsage`); `subagents=N` shows how many subagents the main agent started.
- Output: progress then report as in `compare`.
- FS changes: snapshot refs, worktrees outside repo, `.git/saw/runs/<id>/`, result refs. User working tree untouched.
- At least two `--agent` values are required. The prompt is passed to the agent but not stored in `run.json`.
- Attempt statuses: `completed`, `check_failed`, `setup_failed`, `failed`, `timed_out`, `interrupted`. Exit: 130 if interrupted, 124 if any attempt timed out, 1 if any attempt is not `completed`, else 0.

### compare
- Syntax: `saw-my-agent compare [<run_id>] [--json]` (defaults to latest run)
- Output: `Run <id>  base <snap>` then one line per attempt: `<id>/<n>  <agent>  <status>  check=PASS|FAIL|-  <files|?> files  tokens=<in>/<out>  cost=<$|unknown>  <ms>ms`. Unknown values print `?`/`unknown`, never 0.
- No ranking or verdict is computed today (planned).

### adopt
- Syntax: `saw-my-agent adopt <run_id>/<n> [--branch <name>]`
- Default branch name: `saw/<run_id>-<n>`.
- Applies the attempt's delta (baseline -> result) on the base snapshot's parent commit and creates a branch there; rejects deltas overlapping pre-existing dirty edits. Does not checkout. Existing branch: `git branch` fails (exit 1).
- Output: `Created branch <name> (not checked out)`.

### clean
- Syntax: `saw-my-agent clean [--runs] [--older-than <age>] [--apply]` (age like `30s`, `10m`, `2h`, `7d`; default no age filter)
- Dry-run default. Without `--runs`: removes registered, finished worktrees confirmed by `git worktree list`. With `--runs`: removes readable run directories and their `refs/saw/runs/<id>/*` with no active worktree (a `cleanup.json` marker makes interrupted cleanup resumable). Snapshot refs are never removed. Objects are reclaimed by `git gc`.

## Machine output

`--json` prints one JSON document (JSON lines streaming via `--json-stream` is planned, not yet implemented). Field names follow the structs in DATA_MODEL.md. Human output may change between versions; JSON is versioned via `schema_version`. Existing top-level arrays are kept unversioned for compatibility; pass `--json-envelope` (requires `--json`) to receive `{ "schema_version": 1, "data": ... }`. `--json init` prints `{ "schema_version": 1, "state_dir": ... }`.

## Exit codes

From `Error::exit_code` (`src/error.rs`) and process outcomes (`src/process.rs`): 0 success; 1 operational failure (git, IO, JSON, unsafe path, snapshot not found/ambiguous, `Error::Operational`); 2 usage or environment error (git missing, not a repo, bad args, doctor with any `fail`); 3 lock held; 70 internal `guard` failure (`Error::Guard`); 124 timeout; 130 interrupted (Ctrl-C); otherwise the wrapped command's code for `guard`. Exit 4 for `race --fail-on-check` is planned, not implemented.

## Future TUI

Ratatui viewer for `log` and `compare` is a post-MVP idea; not justified until the data model is stable.

### activity
- Syntax: `saw-my-agent activity [<session>] [--text [--expand]] [--changes] [--insights] [--attention]`.
- `--insights` adds, per session, evidence-backed observations, tool and MCP server timing, file use and notes on what could not be checked (changes without an edit call are not judged when calls may be missing or unplaceable: a call without a path, an unreadable or full log, a shared guard, or an old log from another worktree; a reread counts only one agent reading the same range; a race attempt is reported only for calls into the current checkout; a log over the read limit has unknown, not zero, call counts): an outline after the session's calls (and after its changes with `--changes`) in `--text`, an `insights` field in `--json`. It reads the same change sets as `--changes` but does not print them unless asked. The interactive browser ignores the flag and always shows its own `Insights` row. It cannot be combined with `--storage`, `--prune-days` or `--recover-prune`.
- File changes: a hook session links to the guards it ran under (`guard_id` on its records), a race attempt to its baseline and result trees, and a `guard` run without hook records is listed as its own `guard <id>` session (v0.2+ guards; older ones stay with `show`). Changes are read-only diffs between saw snapshots: a guard's cover the whole working tree during the guarded command (user edits included, ignored files excluded); a race attempt's cover its worktree. Guard records must name a `guard before` snapshot and a `guard after <before>` snapshot, and race records (`run.json`, regular file ≤ 1 MiB) must match their evidence refs; otherwise a note explains why changes are unknown. Guards referenced by any hook log, loaded or not, are not listed separately (logs moved to retention quarantine are not scanned). A session without a guard shows "Not recorded"; an unfinished guard shows its recovery snapshot.
- `--changes` adds change sets to `--text` (file list and restore hint) and `--json` (`changes` per session). With `--text --expand --changes`, each file's patch is printed. Patches compare the two stored blobs directly (no path lookup, so `.gitattributes` diff settings, textconv and external diff tools do not apply), decode content leniently, drop a trailing CR per line, escape control characters, and keep 256 KiB per file; blobs over 512 KiB, binary content (NUL byte) and submodules are described instead. A CRLF→LF-only change therefore shows matching lines. Without `--changes`, output and cost are unchanged.
- Subagent tree: an Agent call's `PostToolUse` records `launched_agent` (`tool_response.agentId`) and `launch` (`completed` / `async_launched`); nothing else from `tool_response` is stored. Calls whose `agent_id` matches nest under that Agent call; race subagent calls nest via `parent_call` (`parent_tool_use_id`). Unlinked subagent calls stay flat with `↳`. A foreground Agent's link arrives with its `PostToolUse`, so its subagent calls appear flat until the Agent call finishes.
- `activity --storage` reports hook log and quarantine bytes as JSON. `activity --prune-days 30` previews owned, closed v2 hook logs older than 30 days. `activity --prune-days 30 --apply --expected <preview_token>` moves them to quarantine on Windows/Linux. Race logs, legacy logs and ambiguous sessions stay in place. Quarantine does not free disk space. Use `activity --recover-prune` to roll back an interrupted batch only; conflicting newer files block recovery.
- Activity reads up to 16 MiB per file and budgets 64 MiB across matching logs, most recently modified first. Skipped files increment the unreadable count. Specify a session to narrow the selection.
- Reads `.git/saw/activity/*.jsonl` (hook sessions) and `.git/saw/runs/<id>/<n>/activity.jsonl` (race attempts), newest first. `<session>` filters by label (`hook <claude-session-id>`, `race <run>/<n>`), case-insensitive substring.
- On an interactive terminal: a live table that reloads every two seconds. Click a session or call to toggle details, scroll with the wheel, or press Tab to cycle All/MCP/Failed. STALE means the last refresh failed. The table shortens long targets; expand a row to inspect the recorded input. An open session starts with one `Changes` row per guard or attempt; Enter opens its file list, Enter on a file shows its patch (+ green, − red, @@ cyan, first 2000 lines), Left goes back. Change sets and patches are computed when first shown and cached; the two-second refresh recomputes only sets that were still running or unknown. Filters hide `Changes` rows. Keys: Up/Down or j/k, PageUp/PageDown, g/G, Enter/Space toggle, Right/l expand, Left/h collapse, `e`/`c` expand/collapse all, `/` filter (tool, target or input text), `m` MCP only, `f` failed only, `q`/Esc/Ctrl-C quit. Otherwise (piped, `--text`) an outline; `--expand` adds each call's full input.
- `--attention` lists, per session, packages the agent brought in (npm, Python, Cargo) and other steps that can run code later, as `!` (check now) or `·` (to know), each with its calls, files and one suggested step; `attention` in `--json` has `findings` (`level`, `kind`, `text`, `advice`, `calls`, `paths`) and `not_checked`, which is never empty. Check now: a package from Git, a URL, another registry or a folder outside the project; an npm package or project script that runs on install; a download piped into an interpreter; `npx`/`uvx` running a package from Git, a URL or a folder outside the project; a changed file that runs commands by itself (`.claude/settings*.json`, `.claude/hooks/`, `.mcp.json`, `.maki/`, `.vscode/tasks.json`, `.cursor/`, `.husky/`, `.github/workflows/`); another registry. To know: other new or changed packages, installs that no lockfile confirms, `npx`/`uvx` runs by name, refused edits of the files above. At most 200 package files are compared and 100 findings listed per session; `not_checked` says what was left out. A moved manifest is compared with the one it was. Finding texts mask credentials and query strings in URLs; the calls printed as evidence are the recorded commands, unmasked. Nothing is looked up online (ADR 0011). In the browser the `Attention` row sits above `Insights` and appears only when there are findings.
- In the browser, an open session has one `Insights` row after its `Changes` rows, closed by default, showing how many observations need review. Enter or Right opens it: one row per observation (Enter shows the calls and paths behind it, up to 20 of each), then aligned tables of the top 8 tools, MCP servers and top 10 files (long names keep their end; the `Unknown` and `Changed` columns appear only when there is something to put in them) and notes on what could not be checked (an unknown duration or change status is `—`). Files outside the checkout are one observation, however many. Left closes one level. The row is hidden while a search or filter is active.
- `--json`: array of sessions with their entries. Unknown outcomes are `ok: null`, shown as `?`. Subagent calls carry `agent_id` and, when Claude reported it, `agent_type`; repeated `SubagentStop` markers for the same subagent are folded into one, and stops from Claude Code's internal agents (no matching `SubagentStart`, empty agent type) are not listed as subagents. Durations read `850ms`, `3.5s` or `2m12s` in both the browser and `--text`.
- Control characters in tool inputs are escaped before display.

### hook
- Syntax: `saw-my-agent hook` (called by Claude Code, JSON on stdin), `hook --install`, `hook --print-config`, `hook --status`, `hook --uninstall [--apply]`.
- Maki: `hook --print-config --maki [--global]` prints a Lua plugin with its setup steps; nothing is installed or edited. The plugin calls `hook --maki [--global] --payload-file <path>`, which reads events, one JSON object per line, from that file instead of stdin with the same cap, silence and exit 0. An event may carry `ts_ms`; a time in the future is replaced by now. Print the plugin again after upgrading saw-my-agent: a newer plugin needs a binary at least as new. The project variant follows only the repository Maki was started in. `--global` covers every repository, records metadata only and sends no inputs; Claude Code's own hook settings are not consulted for Maki. Install it for the project or globally, not both: a metadata-only copy may win. Limits: subagent and script calls are not reported by Maki (ADR 0010); Maki over ACP sends no events, per its documentation.
- `hook --uninstall` previews local removal without writes. `--apply` removes exact default handlers only; customized or duplicate matches require manual review. Other handlers remain. A second removal does nothing. No activity history is deleted.
- `hook --install --global` and `hook --uninstall --global` preview user settings changes even outside Git. Add `--apply` to confirm. `hook --print-config --global` prints the user hook. Backups and lock live in `saw-my-agent/` under the Claude config directory. Restore a reviewed global backup to user `settings.json`.
- The global handler records metadata only. It skips non-Git directories, mismatched repository identities, disabled recording and installed, partial or invalid local hooks. Local hooks retain their own limits. Race subprocess hooks are skipped because the stream already supplies activity. A manually configured unscoped command is not metadata-only; review it before installing globally.
- Before replacing existing local settings, install and uninstall save the original bytes under `<git-common-dir>/saw/claude-settings-*.bak`. Keep backups private. To undo, review any subsequent edits before copying the reported backup back to `.claude/settings.local.json`. JSON reports `changed` (handler count), `applied`, and `backup`. The repo lock serializes cooperating writers. A final content check cannot prevent an external editor racing the rename.
- `hook --status` reads repository `.claude/settings.local.json` and user `settings.json` under `CLAUDE_CONFIG_DIR` (absolute) or `~/.claude`. It reports `local` and `global` separately in text or JSON. `installed` means all seven lifecycle events have an unconditional recognized command. Two-event installations are `partial`; rerun installation for the same scope to upgrade. Limited coverage or disabled hooks are `partial`; no matching command is `absent`; a command for the other scope only (for example the local command in user settings) is `wrong_scope`. Unknown scope is `unavailable`. Unsafe, unreadable, malformed or oversized (>1 MiB) settings are `invalid` (exit 1). This checks configuration only, not effective policy or delivery.
- The hook handles `SessionStart`, `SessionEnd`, `SubagentStart`, `SubagentStop`, `PreToolUse`, `PostToolUse` and `PostToolUseFailure`. Other events are ignored. It prints nothing, always exits 0, keeps at most 8 MiB of the payload (and reads the rest so the agent never gets a broken pipe), never takes the repository lock, and never stores the tool's response.
- `--install` merges the hook into `<repo>/.claude/settings.local.json`, keeping other settings; it refuses (exit 1, file untouched) if that file is not valid JSON. Requires `saw-my-agent` on `PATH` for Claude Code.
- For new hook and race records, `SAW_RECORDING_MODE` and `<git-common-dir>/saw/recording-mode` (plain UTF-8, at most 64 bytes) set independent limits. The stricter wins: `off` skips activity logs, `metadata` stores no input or error text, `preview` keeps inputs up to 2 KiB or a bounded preview with identifying fields and omits error text, `full` keeps capped input and hook error text. Missing limits default to `full`; invalid limits disable recording. Hooks check each invocation, races once per attempt. Existing logs, snapshot contents and race metrics are unaffected.
- Activity folds tool starts and results by session, guard, agent and call ID. `running` means a start was observed without a matching result, not that the process is known to be alive. Session end changes unfinished calls to unknown. JSON also provides lifecycle markers and optional end time. Inputs over 16 KiB keep a 2 KiB preview with `_truncated: true` and bounded identifying fields such as `file_path` and `command` (see DATA_MODEL.md).
