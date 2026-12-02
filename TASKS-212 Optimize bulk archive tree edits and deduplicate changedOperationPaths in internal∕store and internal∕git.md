# TASKS-212: Optimize bulk archive tree edits and deduplicate changedOperationPaths in internal/store and internal/git

Status: merged

## Description

Two related overhead sources exist in `internal/store/archive.go` and `internal/git/operation_safety.go`:

1. In `archiveMovesTreeEdits` (`internal/store/archive.go:207-244`, called from `commitFiles` at `internal/store/commit.go:369` and prospective `moveTasks` at `archive.go:135`), even though `commitFiles` already built a `TicketSnapshot` for `head.ID` (`commit.go:275`), `archiveMovesTreeEdits` calls `repo.Entry(head, move.source)` in an O(M) loop (each crossing cgo for `git_commit_lookup` + `git_commit_tree` + `git_tree_entry_bypath`). Furthermore, `WorktreeBlobIDs` and `WriteWorktreeBlobs` (`internal/git/operation_safety.go:92-123,372-395,450-530`) cross cgo ~5 times per input (`filter` attribute, `working-tree-encoding`, `git_filter_list_load`, `git_filter_list_apply_to_buffer`, `git_odb_hash`), totaling ~10M+ cgo crossings for M archived tickets.
2. In `changedOperationPaths` (`internal/git/operation_safety.go:182-246`), every diff delta appends both `delta.old_file.path` and `delta.new_file.path` without checking equality. Every modified regular file therefore appears twice in `paths`, causing `sparseOperationPaths` (`internal/git/sparse.go:458-476`) and `validateCheckoutOperation` (`operation_safety.go:214-237`) to run `Lstat`, `git_tree_entry_bypath`, and `git_attr_get` twice per modified file during `tasks merge` checkouts.

## Fix Approach

- Pass or reuse `TicketSnapshot.committedEntry` (or a single `Tree`/`TreeAt` lookup per unique source directory) in `archiveMovesTreeEdits` (`internal/store/archive.go:207-244`) instead of invoking `repo.Entry(head, move.source)` per move.
- Batch the filter-attribute, `working-tree-encoding`, clean-filter, and ODB-hash loop of `WorktreeBlobIDs` / `WriteWorktreeBlobs` (`internal/git/operation_safety.go`) into a single-crossing C helper using `git_attr_get_many` (following `task_preflight_index` in `internal/git/encoding.go:518`), preserving all fail-closed filter/encoding rejections and bounds checks.
- In `changedOperationPaths` (`internal/git/operation_safety.go:182-200`), skip appending `delta.new_file.path` when it equals `delta.old_file.path` (or deduplicate `paths` once before returning).
- Verify against existing archive optimization, encoding/filter safety, and sparse checkout tests.

## Verification

- Run `go test -race ./internal/git ./internal/store ./internal/cli -run 'Test.*Archive|Test.*Operation|Test.*Encoding|Test.*Filter|Test.*Checkout|Test.*Sparse'`.
- Run `bin/vet` and `bin/check-format`.
