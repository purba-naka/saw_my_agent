# AGENTS.md

Guidance for AI coding agents working on `saw_my_agent`. These are project conventions; explicit instructions from the maintainer take precedence.

## Orientation

- Read `docs/ARCHITECTURE.md`, `docs/DATA_MODEL.md` and `docs/CLI_DESIGN.md` first. Implement one task at a time.
- Maintainer-only notes are kept locally and are not in the public repository: `docs/IMPLEMENTATION_PLAN.md` (`SMA-xxx` tasks), `docs/OPEN_QUESTIONS.md`, `docs/FEASIBILITY.md`, `docs/AUDIT.md`. Use them when present; do not recreate them.
- The maintainer is learning Rust. Prefer simple, idiomatic code with short explanations of non-obvious choices in your summary. Avoid clever generics, macros, and lifetimes unless needed.
- Do not add dependencies beyond those already in `Cargo.toml` without asking. Never add tokio, sqlite or git2/gix in the MVP. `ratatui` is allowed for the activity browser (`src/tui.rs`) by maintainer decision; no other TUI crates.

## Architecture boundaries

- Single Cargo package (lib + bin). The mock agent is built into `src/runner.rs` (`mock:pass` / `mock:fail` specs); there is no `tools/` directory. Binary `saw-my-agent` stays thin; logic lives in the library.
- Modules (`src/lib.rs`): `activity`, `attention`, `changes`, `retention`, `style`, `tui`, `cli`, `commands`, `diff`, `doctor`, `error`, `git`, `guard`, `insights`, `lock`, `process`, `race`, `restore`, `runner`, `snapshot`, `store`, `timefmt`, `workspace`. Only `git` builds git commands. Only `runner` spawns agents and setup/check commands. All child processes go through `process::Managed`.
- A module is `src/foo.rs` plus child files in `src/foo/` (unit tests in `src/foo/tests.rs`). Paths like `src/tui.rs` in these docs mean the whole module.
- Synchronous code; threads and channels for concurrency.

## Safety rules (hard)

1. Never modify the user's index, HEAD, branches, stash, or working tree except through `restore --apply`, `adopt` (branch creation only), or observed `guard`. Anything else is a bug.
2. Destructive commands are dry-run by default and take a safety snapshot before applying.
3. Never persist raw agent output or conversation text unless `--keep-raw`. Never store system/init payloads or tool outputs. The activity log (`src/activity.rs`) stores tool *inputs* by explicit maintainer decision: local only, size-capped, documented as possibly containing secrets.
4. Unknown data is `None`/`Unknown`, never zero.
5. Never use private agent session files.
6. Tests must not require network or API keys, and must run in temp directories. Never run tests that touch the real repo's index.

## Testing expectations

- Every task ships tests. Use the `TempRepo` helper (`tests/common`) for git integration tests, `env!("CARGO_BIN_EXE_saw-my-agent")` with `std::process::Command` for CLI tests, `insta` for golden output (added when reports exist).
- Parser changes need a fixture. Unknown events and fields must not fail parsing.
- Run `cargo fmt`, `cargo clippy -- -D warnings`, `cargo test` before finishing.

## Style

- No `.rs` file over 500 lines (`tests/file_size.rs` enforces it). Split by responsibility and re-export so callers keep their paths.
- Errors: one `thiserror` enum in `src/error.rs` with an `exit_code()` mapping; `main` only prints and exits. (`anyhow` was dropped as unnecessary.)
- No comments restating code; document invariants and why.
- Windows is a first-class platform: use `Path`/`PathBuf`, avoid shell-specific assumptions, test path edge cases.

## Workflow

- Small commits per task, message `SMA-xxx: summary`. Do not commit unless asked.
- Update docs and add an ADR when changing a decision. Record experiment results in `docs/FEASIBILITY.md` when it is present (maintainer-local).
- Do not claim capabilities of external tools without a source or experiment; mark UNVERIFIED.
