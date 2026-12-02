# TASKS-181: Preallocate readRegularFile and cache settled validateIndexFormat results

Status: active

## Description

Split from TASKS-167 (Performance audit round 2 of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d`, Finding 6).

### Problem

Every status, index audit, merge, checkout, worktree-add, and worktree-validation method calls `validateRepositoryIndex` (`internal/git/index.go:140-142`) -> `validateIndexFormat` (`internal/git/index_format.go:14-99`) -> `readRegularFile` (`internal/git/repository_format_safety.go:67-74`):

1. `readRegularFile` discards the `os.FileInfo` returned by `openRegularFile` and calls un-preallocated `io.ReadAll(file)` starting at 512 bytes, causing ~14-16 reallocations and 2-3x copy churn on a 5-25 MB `.git/index` in large repositories.
2. `validateIndexFormat` never caches validation across unchanged index files, so a single non-fast-forward `tasks merge` reads and parses the implementation repository's `.git/index` 11 times and a single `store.Session.commitFiles` call reads and parses the tasks index 5-6 times (`internal/store/commit.go:172-303`).

### Fix Approach

- Preallocate the read buffer in `readRegularFile` (`internal/git/repository_format_safety.go:67-74`) using `info.Size()+1` (matching `readConfigurationFile` at `internal/git/config_include_policy.go:155`).
- Add a small bounded cache for successful `validateIndexFormat` results keyed by canonical index path plus `state.SameVersion` and `state.VersionSettled` (using `openRegularFile`'s `fstat` `os.FileInfo` without following symlinks, and falling back to a full read and parse whenever metadata changes, is unsettled/racy, or fails validation).
- Add unit tests in `internal/git/index_test.go` verifying cache reuse on settled unchanged indexes, immediate invalidation on index modification or racy-stat timestamps, and continued rejection of unsupported/corrupt index formats.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*Index'`
