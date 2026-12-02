# TASKS-147: Eliminate per-entry cgo loops and double index parsing in Status, readableDirectories, and index flag audits

Status: merged

## Description

Split from TASKS-132 (Performance audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 3).

### Problem

Cleanliness checks on implementation worktrees (`Repository.RemoveWorktree` at `internal/git/remove.go:74-89`, `destinationChanges`/`requireClean`/`requireInspectable` at `internal/cli/merge.go:511-557`, and `cleanMergedWithPreview` at `internal/cli/command_cleanup.go:563-580`) call `Status(false)` and `IndexEntries()` back-to-back:

1. Both `Status` (`internal/git/inspect.go:473`) and `IndexEntries` (`internal/git/index.go:51`) call `validateRepositoryIndex(repo)`, reading and parsing `.git/index` twice in Go while libgit2 also parses `.git/index` twice (`git_index_read` in `Status`, `git_index_open` in `IndexEntries`).
2. `readableDirectories` (`internal/git/inspect.go:417-432`) loops over all N index entries in Go, performing `C.git_index_get_byindex` + `C.GoString` + `filepath.Dir` per tracked file.
3. `IndexEntries` (`internal/git/index.go:48-80`) performs 2+ cgo calls and a `C.GoString` allocation per entry, even though all implementation-worktree callers only test boolean flags (`AssumeValid`, `SkipWorktree`, `IntentToAdd`, stage != 0, gitlink `0160000`) and discard the slice.

### Fix Approach

- Following ADR-0012's single-crossing C-helper pattern (as in `task_index_has_sparse_flags` at `internal/git/sparse.go:349`), add a single-crossing C index-audit helper (or combined status + index-flag audit method on `*git.Repository` that validates `.git/index` once and shares the already-refreshed `*C.git_index`) returning only summary flags (or only flagged/gitlink paths where needed) without copying all index entries to Go.
- Extract unique tracked parent directories in C inside `readableDirectories` (or perform directory-readability enumeration using a packed unique directory slab from C) to eliminate O(N) per-entry cgo crossings and per-file Go string allocations.
- Update `RemoveWorktree`, `destinationChanges`, `requireClean`, `requireInspectable`, and `cleanMergedWithPreview` to use the single-pass audit helper.
- Keep `copyNativeBytes` bounds checking and preserve exact error behavior for unreadable directories, assume-valid, skip-worktree, intent-to-add, conflicts, and gitlinks.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*Status|Test.*Index|Test.*Remove|Test.*Worktree'`
- `go test -race ./internal/cli -run 'Test.*Merge|Test.*Cleanup|Test.*Workflow'`
