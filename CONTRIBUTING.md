# Contributing

The project is experimental. The crate builds and is tested on Windows and Linux; macOS is unverified. Before contributing code:

1. Read `docs/ARCHITECTURE.md`, `docs/DATA_MODEL.md`, `docs/CLI_DESIGN.md` and `AGENTS.md`.
2. Open an issue before starting large work.
3. Keep changes small and tested. No API keys are needed: tests use the built-in `mock:pass` / `mock:fail` agents.
4. Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test -- --test-threads=1` before opening a pull request. See `docs/TESTING.md` for the tests that need a restricted `PATH`.
5. Update the relevant doc if behavior changes, and add an ADR under `docs/adr/` for architecture-level decisions.

The project keeps to Git subprocesses, synchronous Rust and no database; changes that add async runtimes, `git2`/`gix` or SQLite will be declined for now. The only TUI is the activity browser (`ratatui`).
