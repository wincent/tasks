# TASKS-251: Remove redundant ValidateWorktreeContents pass for archive moves and renames in Session.commitFiles

Status: merged

## Description

From `TASKS-227` (finding #9, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`). Scheduled after `TASKS-242` touches `internal/store/commit.go`.

In `(*Session).commitFiles` (`internal/store/commit.go:323,366-390`), when committing archive moves (`options.moves`) or a task rename (`options.rename`), `commitFiles` calls `store.Repository.ValidateWorktreeContents(contents)` at line `323` (running `task_clean_worktree_batch` in validate mode over all M moved files) and immediately afterward calls `archiveMovesTreeEdits` -> `repo.WorktreeBlobIDs` (running `task_clean_worktree_batch` in hash mode over all 2*M source and destination paths without writing ODB objects) or `WriteWorktreeBlob` (which already validates filters/encodings and cleans before writing any ODB blob). Ordinary commits already skip this extra pass because `WriteWorktreeBlobs` validates atomically before writing.

## Fix Approach

- Remove the redundant `ValidateWorktreeContents(contents)` call for `options.moves` and `options.rename` in `(*Session).commitFiles` (`internal/store/commit.go:323`), verifying that `archiveMovesTreeEdits` (`WorktreeBlobIDs`) and `WriteWorktreeBlob` / `WriteWorktreeBlobs` perform all required filter/encoding pre-write checks before any ODB blob or ref write occurs (and preserve exact error precedence when both moves/renames and extra files are present).
- Verify archive, rename, filter-rejection, and encoding-rejection tests in `internal/store/`.

## Verification

- Run `go test -race -count=1 ./internal/store -run 'Test.*Archive|Test.*Rename|Test.*Commit|Test.*Filter|Test.*Encoding'`.
- Run `bin/vet` and `bin/check-format`.
