# 0006. Limit activity recording at ingestion

## Context

Tool inputs and failure messages can contain secrets. Hiding them in the viewer would leave them in logs and exports.

## Decision

Apply the stricter of the process and Git common-directory recording limits before writing hook or race activity. Invalid settings disable activity. Keep the existing full default for local hooks and races. A future global installer must explicitly limit global-only delivery to metadata by default; do not infer provenance from a session ID.

## Consequences

Linked worktrees share the repository limit. Metadata keeps tool names, timing, outcome and session identifiers, not input or error contents. Preview can still expose secrets. The limit does not erase older logs or change snapshots, race metrics or the agent's own storage.
