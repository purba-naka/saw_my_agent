# 0009. Keep identifying fields when truncating tool input

## Context

Inputs over 16 KiB (2 KiB in preview mode) were replaced by a marker and a preview. The preview is the start of the serialized JSON, so `file_path` or `command` was often lost, and large Write/Edit calls would be missing from file statistics.

## Decision

The truncated object also keeps these top-level string fields when present: `file_path`, `notebook_path`, `path` (Maki's name for it), `command`, `pattern`, `url`, `description` (`Agent` and `Task` calls only; other tools, MCP ones especially, may put body text there). It is an allow-list; content-bearing fields are never copied.

Each is cut on a character boundary to 2 KiB (full) or 512 bytes (preview), counted as JSON-escaped bytes without quotes, so escaping cannot inflate a record. A truncated preview-mode input is therefore at most 8 KiB serialized: a 2 KiB preview (at most 4 KiB once escaped), seven fields of 512 bytes and the wrapper. `metadata` and `off` are unchanged.

## Consequences

A cut field is a prefix of the original with no per-field marker; `_truncated` marks the whole input, so do not treat truncated inputs as identical. Commands, URLs and descriptions may hold secrets, as the preview already could. Existing logs are not rewritten and stay without these fields.
