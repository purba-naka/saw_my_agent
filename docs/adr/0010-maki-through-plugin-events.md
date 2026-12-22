# 0010. Record Maki through its public plugin events

## Context

Interactive Maki sessions left no trace in `activity`. Maki has no hook commands like Claude Code, but its documented Lua API fires `ToolStart`, `ToolDone` and `SessionEnd` with the call ID, input, outcome and duration, and without the tool's output. (`ToolStart` has only the ID and tool name.) Its job API cannot write to a child's stdin.

## Decision

Ship one small Lua plugin, printed by `hook --print-config --maki`. It turns those events into the payloads the Claude Code hook already understands and passes them, one JSON object per line and with the time each happened, to `saw-my-agent hook --maki --payload-file <file>`. Maki waits for a callback before it delivers the next event, so callbacks only queue; a background task sends whatever has gathered in one process, and `SessionEnd` sends the rest. (0.5.0 started one process per event inside the callback and lost most of a burst of 40 parallel calls when Maki exited right after.) The project variant records only the repository Maki was started in, with inputs; the `--global` variant records every repository and never sends inputs. After `/cd` into another repository the first log is closed. Truncation, locking and guard links stay in one place, and the log format is unchanged. The user installs the plugin; saw-my-agent never edits Maki's configuration.

Recorded tool names and inputs stay as Maki sent them. Code that matches on names goes through `activity::canonical`, and `activity::file_calls` also looks inside `batch`.

Not used: Maki's session files and `maki session export`, which contain conversation text and tool output.

## Consequences

Maki sends no events for the calls a subagent (`task`) or script (`code_execution`) makes. Such sessions say so and are not checked for changes without an edit call. A call stopped with Esc gets no result event, so the plugin reports it as interrupted, with unknown input, once the session is idle. A background command is reported when it starts, so its outcome and duration are those of the launch. Payloads travel as files in Maki's per-session data directory and are deleted after use; if Maki is killed in between, one may stay until the session is recorded again or deleted. With recording set to `off` or `metadata`, the project variant still writes that file; use `--global` to avoid it. Observed with Maki 0.7.4; events may change.
