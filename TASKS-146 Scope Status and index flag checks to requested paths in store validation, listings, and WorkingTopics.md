# TASKS-146: Scope Status and index flag checks to requested paths in store validation, listings, and WorkingTopics

Status: active

## Description

Split from TASKS-132 (Performance audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 2).

### Problem

Multiple store and CLI paths run a full-worktree `Repository.Status(true)` (with `INCLUDE_IGNORED | RECURSE_IGNORED_DIRS` plus recursive `os.ReadDir` in `readableDirectories` across all of `tasks/`, `archive/`, and `storage/`) and a full `Repository.IndexEntries()` copy across cgo even when checking a single path or zero paths:

- `Store.cleanSelectedWithIndex` (`internal/store/commit.go:87-121`) typically validates 1 ticket path on `create`, `comment`, `close`, `edit`, `run`, `merge`, and `cleanup`.
- `printTaskListing` (`internal/cli/command_listing.go:136-150`) runs full `Status(true)` on every non-JSON `tasks`, `list`, `search`, and `archive -q`, even when `len(selected) == 0`, and always walks `storage/` (never listed) and `archive/` (even when `--include-archived` is false).
- `Store.workingTopics` (`internal/store/topics.go:75-125`, called from `cleanupPass` at `internal/cli/command_cleanup.go:341-379,483-516`) scans `storage/` and copies all clean index entries across cgo solely to inspect dirty/flagged ticket files.

### Fix Approach

- Add a path-scoped status and index-flag helper on `*git.Repository` (using libgit2 `git_status_list_new` with `options.pathspec` + `GIT_STATUS_OPT_DISABLE_PATHSPEC_MATCH` and direct `git_index_get_bypath` / conflict-stage lookup, checking directory readability only along parent directories of the requested paths), preserving all safety invariants tested in `internal/store/selected_filter_safety_test.go` and `internal/git/inspect_test.go`.
- Use the path-scoped helper in `Store.cleanSelectedWithIndex` and `printTaskListing`, and short-circuit `printTaskListing` to skip `Status` when `len(selected) == 0`.
- In `Store.workingTopics`, avoid walking `storage/` and inspect only flagged/conflicted index entries instead of copying every clean index entry to Go.
- Add tests covering path-scoped status/index checks (including untracked/ignored/unreadable parent directories, conflicts, assume-valid, skip-worktree, and empty listings).

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*Status|Test.*Index'`
- `go test -race ./internal/store ./internal/cli -run 'Test.*Selected|Test.*Topic|Test.*Listing|Test.*Cleanup|Test.*Commit'`
