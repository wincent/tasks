# TASKS-111: Allow absent assume-unchanged tickets in store.WorkingTopics

Status: merged

## Description

Follow-up from the final review sweep of TASKS-85 through TASKS-107 (specifically TASKS-101).

In `internal/store/topics.go` (`workingTopics`, lines 106-125 and 146-156), index entries with `AssumeValid` (set via `git update-index --assume-unchanged`) are added to `candidates` with `allowMissing := entry.SkipWorktree || entry.Stage != 0`, which evaluates to `false` for `AssumeValid`. Because libgit2's `Status` suppresses worktree-deletion entries for `--assume-unchanged` files, a committed ticket marked `--assume-unchanged` and deleted from the working tree causes `regularContents` to return `(nil, nil)` and `WorkingTopics` / `RecordedTopics` to fail with `task disappeared while reading`. Previously `RecordedTopics` walked the working tree via `os.ReadDir` and skipped missing working files while retaining the committed topic from `HEAD`.

## Steps

1. Include `entry.AssumeValid` in `allowMissing` (`allowMissing := entry.SkipWorktree || entry.AssumeValid || entry.Stage != 0`) in `internal/store/topics.go`.
2. Add a regression test in `internal/store/topics_test.go` covering a committed ticket with `--assume-unchanged` removed from disk, verifying that `WorkingTopics` succeeds without error and `RecordedTopics` preserves the committed topic.
3. Verify with `bin/test`, `bin/vet`, and `bin/check-format`.
