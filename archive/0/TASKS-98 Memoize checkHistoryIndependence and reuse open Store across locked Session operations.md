# TASKS-98: Memoize checkHistoryIndependence and reuse open Store across locked Session operations

Status: merged

## Description

Split from TASKS-81.

Because `refs/heads/tasks` is an orphan branch sharing no commits with `refs/heads/main`, `checkHistoryIndependence` (`internal/store/store.go:99-125`) calls `repo.MergeBases(tasksID, ref.ID)`, which must walk the entire reachable commit graph of both `main` and `tasks` to prove the merge-base set is empty. Every `store.Open`, `store.Inspect`, `Session.Preview`, `Session.Ensure`, `MetadataSignatures`, `observedNumbers`, and `commitFiles` call (`internal/store/preview.go:80-82`, `commit.go:151,317`, `signatures.go:23`, `number.go:64`, `internal/cli/command_store.go:98`, `command_create.go:42-67`, `mutate.go:83-88`, `merge.go:56-166`) independently reopens the tasks checkout and re-runs `checkHistoryIndependence` — running the full-repo walk 5 times per `tasks create` and 8+ times per `tasks merge`.

## Steps

1. Memoize proven-independent `(commonDir, tasksID, targetID)` tuples in a bounded, concurrency-safe in-process cache in `internal/store/` (since commit ancestry for immutable OIDs cannot change; ensure non-independent / error results are not falsely cached).
2. Reuse the open `*Store` across locked `Session` phases (`Preview`, `NextTaskNumber`, `Ensure`, `CommitFiles`) where safe instead of reopening the tasks checkout up to 5 times within a single command.
3. Add unit tests verifying cache hit behavior, cache bounds, and that changed ref OIDs or non-independent histories are still validated and rejected.
4. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
