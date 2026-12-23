# 0012. Restore only some files

## Context

`restore` took back everything since a snapshot. Often only part of what an agent did is unwanted.

## Decision

`restore <id> <paths>` takes files and folders, relative to the current folder as in Git. No patterns and no parts of files.

The selection is all or nothing: a path with nothing to restore is an error, so a typing mistake is not taken for success. The safety snapshot still covers the whole working tree. Deleting new files keeps its full rules (`--delete-new`, full ID, `--expected-tree`), also for a file that is named; the preview prints the command instead.

The journal names a file by its place among all changes between the safety snapshot and the target. A partial restore keeps those places and leaves gaps, so the journal format and `recover` did not change, and an older version can roll it back.

After writing, each restored file is compared with the snapshot; that decides success and closes the journal. Other files are never written, but may look different afterwards when something else changed them or a restored `.gitignore` hides or shows them. They are reported, not treated as a failure. Before, any difference in the whole tree failed the restore and left a journal that `recover` refused.

`recover` deletes before it creates, so that a file can return where the restore had made a folder. It removes only folders that the restore needed and that hold nothing but what it wrote. `verified` is false when the working tree could not be looked at afterwards.

## Consequences

A rename needs both names. Files that belong together, such as a manifest and its lockfile, can end up out of step. Choosing files in the `activity` browser is left for later.
