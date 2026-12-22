# 0011. Point out risky supply-chain activity, locally and after the fact

## Context

Agents install packages the user may not know. Models invent package names that others then register (arXiv 2406.10279), known packages get compromised, and malware has persisted in agent and editor configuration. Insights only said that a dependency file changed.

## Decision

A separate `attention` module lists what a session brought in, where it comes from, by which call, and one step to take. It reads recorded commands, file calls and, under a guard or race, manifests and lockfiles before and after. Two levels only: check now, and to know. An ordinary install from the usual registry is one line.

Local only: no network, no new storage, no notification and no blocking. Known vulnerabilities are not looked up, and every report says so. Tools that stop an install before it runs already exist (Safe Chain, Supply Chain Firewall, Socket Firewall); this shows what an agent did.

There is no TOML parser among the dependencies, so `Cargo.lock`, `uv.lock` and dependency tables are read with a line scan of the layouts those tools write. Anything else is reported as not read, never as unchanged. A manifest counts next to the nearest lockfile above it: what that lockfile already lists is not new, but an unusual origin is only dropped when the lockfile shows one too. Package files inside `node_modules` or a virtual environment are counted, not read.

A command shows what was asked for, not what happened. Without a lockfile the text says "asked to install". For npm, `node_modules` on disk is also read for the names an agent asked for, because parallel installs and `--no-save` leave packages there that no lockfile lists.

## Consequences

Install scripts have run by the time a finding is shown, and `restore` cannot take back stolen credentials. Not visible: variables in commands, script files, code inside a heredoc, `--no-save` installs in a subfolder reached with `cd`, npm `overrides`/`resolutions` and uv `override-dependencies`, calls inside Maki subagents, `.npmrc` contents (never in a snapshot) and pnpm, yarn, bun and Poetry lockfiles. The `manifest_changed` observation was removed from Insights and its JSON.
