# 0007. Correlate observed events and quarantine closed logs

## Decision

Keep append-only hook records with explicit session, agent, guard and call identities. Fold known events when reading instead of running a daemon. Retain legacy records as standalone calls. A child inherits the guard ID, not authority to modify snapshots. Missing evidence stays unknown.

Use an activity lock separate from the guard lock. Only a confirmed preview can move closed, marked hook logs to same-filesystem quarantine. Publish the batch manifest before moves. Interrupted batches require recovery; never overwrite newer activity. No permanent deletion or scheduled retention.

## Limits

File identity, ownership markers and content checks protect against mistakes, not a hostile process with equal filesystem access. The lock coordinates participating writers only. Quarantine uses disk space. Windows and Linux support apply; other platforms are preview-only.
