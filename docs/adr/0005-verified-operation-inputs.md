# ADR 0005: Bind operations to verified inputs

Status: Accepted (2026-12-18). Supersedes the deferred capture decision in ADR 0004 and the Windows Git startup exception.

## Context

A path checked before a second open, a mutable run record and a registered worktree path do not establish which object a later operation will use. E13 also checked the wrong object ID.

## Decision

- Parse Git paths by removing one LF. Never infer a migration from an old, trimmed directory. Clear repository-local Git overrides for internal Git and race stages, but preserve deliberate per-command overrides such as the temporary index.
- Open snapshot files under a `cap-std` directory handle. Send small blobs as length-framed data to Git fast-import with no commits or ref updates, at most 1,024 files or 4 MiB of source bytes per batch. Verify using a second inventory and raw cat-file results. Stream larger files from opened handles through hash-object twice. Reject changes instead of publishing an inconsistent tree.
- Assign suspended Windows children to a Job Object before resuming their sole initial thread. Use a process-specific snapshot instead of system-wide thread enumeration. Cancellation policy remains independent of containment.
- Bind each managed worktree to registry v2 and a matching marker in its Git administrative directory. Verify the detached worktree, location, identity and backlinks before removal. Missing, unverified and legacy entries are not automatically removed.
- Pin base, baseline trees and results under each run's Git ref namespace. Compare the persisted IDs before adoption. Do not derive missing evidence from the record being checked. Run cleanup removes the evidence along with the run.

## Consequences

Old runs remain readable. Adoption without independent evidence requires a new race. Changing the temporary directory can prevent automatic cleanup. Administrative files and refs are trusted independently of run JSON, not against an actor able to rewrite both. Worktrees are not a security sandbox. Batching trades bounded memory and Git fast-import availability for fewer process launches; see E14. No new crate was added.

## Update (2026-12-21)

Implemented as described: handle-bound capture with fast-import batches, Windows suspended spawn plus Job Object, registry v2 with a `saw-owner.json` marker, and run evidence under `refs/saw/runs/<id>/...` (adopt refuses runs without it). Verified on Windows and on Linux in a `--network none` Docker container, which also re-ran the Unix capture race that E14 required. On Unix, group termination is confirmed before success; Linux treats zombie-only groups as exited via `/proc`, and other Unix systems fail closed. macOS remains UNVERIFIED.
