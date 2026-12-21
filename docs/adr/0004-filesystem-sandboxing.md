# ADR 0004: Filesystem sandboxing for restore

Status: Accepted (2026-12-18). Revisit if `cap-std` proves unmaintained, if its fallback path (non-`openat2` platforms) is shown to be unsafe, or if `snapshot.rs`'s read path (E13) is later proven exploitable and needs the same treatment.

## Context

`restore::apply` (and `recover`) write and delete files whose relative paths come from a Git diff, inside the repository the user pointed us at. The prior implementation validated each path with a manual, string-based walk (`check_path`, `verify_source`, both using `Path::symlink_metadata`), then performed the actual mutation with plain `std::fs` calls (`create_dir_all`, `tempfile::NamedTempFile::new_in`, `persist`/`persist_noclobber`) built from `repo.root().join(rel)` strings.

This is a textbook time-of-check-to-time-of-use (TOCTOU) shape: the check and the mutation are two separate operations, each re-resolving the same path string from scratch. Nothing stops a directory component from being replaced by a symlink in between. A dedicated adversarial test (`toctou_race_never_writes_restored_content_outside_the_repository`) proved this was not theoretical: a background thread toggling a repo-internal directory between a real directory and a symlink to an external "canary" directory made the old implementation leak restored file content outside `repo.root()` within 5-8 iterations on Linux.

## Decision

Route every mutating restore operation through a single `cap_std::fs::Dir` opened once on `repo.root()` (`open_root` in `restore.rs`): `create_dir_all`, `open_with`, `rename`, `hard_link`, `remove_file`, `remove_dir`, and the metadata reads used to decide what to do (`symlink_metadata`, `is_file`, `metadata`). `cap-std`'s own resolution (`openat2(RESOLVE_BENEATH)` on recent Linux, with a manual component-walk fallback elsewhere) cannot resolve outside the directory it was opened on, no matter what changes on disk between a check and the syscall that acts on it; the guarantee is intrinsic to how each operation resolves its path, not something we have to get right by checking carefully enough beforehand.

The existing string-based `check_path`/`validate_path` stay, but are now documented as advisory fast-fail checks (clear error messages, early rejection of `.git`, traversal, reserved names), not the security boundary.

## Alternatives considered

| Option | Reason rejected |
|---|---|
| Hand-rolled `openat`/`O_NOFOLLOW` component walk (Unix), raw Win32 handle-relative APIs (Windows) | Correct in principle, but means writing and maintaining two platform-specific unsafe-FFI implementations ourselves, for a security-critical path, in a codebase whose maintainer is learning Rust. High risk of a subtle bug being worse than the problem it solves. |
| Keep plain `std::fs`, just add more checks (re-validate symlink status immediately before each syscall) | This is what the prior code already did (two `verify_source` calls per file). It narrows the window but does not close it, and the fix cannot be verified to actually close it without the same kind of adversarial race test used here, which did in fact still find a leak before `cap-std` was introduced. |
| Accept the risk, document it, do nothing | Rejected once the adversarial test proved it exploitable in single-digit iterations under realistic parallel load, not just as a theoretical edge case. The threat model explicitly includes "agent does something destructive via Bash while we are mid-restore," which is exactly this shape of race. |
| Rewrite `snapshot.rs`'s `inventory()`/`capture_tree` the same way, in the same change | Investigated (E13): the same adversarial test, retargeted at capture, found no leak in ~750 iterations across 4 runs. That path has no slow operation between its check and its read, unlike restore's old `verify_source`, which plausibly keeps its real race window much smaller in practice. Rewriting a much hotter path (every `snapshot`, `guard`, `race` call) without evidence of exploitability was judged not worth the risk right now; a regression test was added as a tripwire instead. |

## Consequences

- New dependency: `cap-std = "4.0.3"` (pulls in `cap-primitives`, `rustix`/`windows-sys` via existing patterns already present for `ctrlc`/`tempfile`, `fs-set-times`, `io-extras`, `ambient-authority`). No other dependency was added in the same change.
- `write_file`/`delete_file`/`action_for`/`verify_source` now take a `&cap_std::fs::Dir` parameter alongside `&Repo`; callers (`plan`, `apply`, `recover`) each open one `Dir` per call via `open_root`.
- Temp-file creation inside `write_file` switched from `tempfile::NamedTempFile` to a hand-generated unique name (`.saw-tmp-<pid>-<nanos>`) opened via `Dir::open_with(create_new)`, because `cap-std` does not provide its own named-temp-file helper; atomicity still comes from `Dir::rename`/`Dir::hard_link`, not from the naming scheme.
- Verified with a from-scratch, library-only reproduction (bypassing our code entirely) that the exact `create_dir_all` + `open_with(create_new)` + `rename` sequence is safe under the same race: 1512 iterations, no leak. This separated "is `cap-std` sound" from "did we wire it up correctly," which mattered in practice: an early rewrite attempt still failed, and the cause turned out to be the *test's own* unguarded `std::fs::write` during its per-iteration reset, not `restore.rs`.
- Performance: not benchmarked separately from the rest of the restore path; `cap-std`'s fast path on Linux uses a single `openat2` syscall per resolution step, comparable in cost to the `std::fs` calls it replaced.

## Trade-offs

A dependency whose correctness we did not write ourselves, for a property (sandboxed path resolution) that is exactly its reason to exist, versus continuing to hand-maintain string-based checks that a real adversarial test showed were insufficient. Accepted the dependency.

## Revisit when

`cap-std` is abandoned or shows a confirmed escape in its own test suite or ours; a future change to `snapshot.rs`'s capture path adds a slow operation between its check and its read (the E13 tripwire test should catch this, but revisit the decision not to harden it if it does); or `openat2` support matters enough on a target platform that the fallback path's safety needs its own dedicated adversarial test (currently only exercised indirectly through the combined Linux Docker environment, kernel 6.18).

## Update (2026-12-21)

The decision not to harden `snapshot.rs` capture was superseded by ADR 0005: capture now opens files under a `cap-std` directory handle and feeds Git fast-import in bounded batches. E13's negative result was found inconclusive (E14). Restore staging also moved outside the worktree. The Linux Docker suite, including the capture TOCTOU tripwire, passed after this change. macOS remains UNVERIFIED.
