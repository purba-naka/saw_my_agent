# ADR 0002: Storage strategy

Status: Accepted (2026-12-17). Revisit if queries across many runs are needed or Git object growth is a problem.

## Context

Need immutable workspace snapshots and small run metadata, local-first, Windows-compatible, without building a VCS.

## Decision

- Workspace snapshots: Git commits created with plumbing and a temporary index (`GIT_INDEX_FILE`), referenced under `refs/saw/`. Access Git by shelling out to the `git` CLI.
- Run metadata: JSON files under `.git/saw/`; events as append-only JSONL; atomic writes for JSON documents.
- No SQLite, no custom object store, no `git2`/`gix` in MVP.

## Alternatives considered

| Option | Reason rejected for MVP |
|---|---|
| SQLite (`rusqlite`) | Schema/migration overhead; data is small and per-run |
| Custom content-addressed store (blake3, zstd) | Reinvents Git; violates "do not build a VCS" |
| `git2` | C dependency/build friction on Windows; extra API to learn |
| `gix` | Plumbing coverage and API churn risk; may fit later |
| Copy-on-write clones | Not available on NTFS by default |
| Copy directories | Slow, large, no dedup |

## Consequences

Dedup and integrity from Git. Refs keep objects alive, so `clean` plus `git gc` are needed. Depends on a `git` binary. Performance depends on process spawn and Git index behavior (E4b).

## Trade-offs

Simplicity and portability over peak speed and query power.

## Revisit when

Snapshot time is unacceptable after optimization; need analytical queries; Git binary dependency is a blocker; or `gix` covers all needed plumbing.
