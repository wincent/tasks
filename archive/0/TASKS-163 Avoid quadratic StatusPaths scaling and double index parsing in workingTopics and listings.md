# TASKS-163: Avoid quadratic StatusPaths scaling and double index parsing in workingTopics and listings

Status: merged

## Description

Follow-up from the final review sweep of audit commits `2925cfa..7b1506e` (TASKS-146 and TASKS-147).

### Problem

1. `Store.workingTopics` (`internal/store/topics.go:75-106`) calls `store.Repository.StatusPaths(scopePaths, true)` (line 97) and immediately calls `store.Repository.FlaggedIndexEntries()` (line 101). That performs two `r.call` locks, two `configuration.apply` witness checks, two full Go `.git/index` parses (`validateRepositoryIndex`), and two libgit2 index parses back-to-back.
2. Both `Store.workingTopics` (which passes every active root ticket filename from `os.ReadDir(store.Path)` plus `"archive"`) and `printTaskListing` (`internal/cli/command_listing.go:136-150`, which passes every selected task path on `tasks list`, `tasks list merged`, and `tasks list --include-archived`) pass unbounded `P`-element path arrays into `Repository.StatusPaths` (`internal/git/inspect.go:1303-1334`). In libgit2, `git_status_list_new` with `options.pathspec` linearly scans all `P` pathspecs per tree/index/workdir entry (`O(N * P)`, degrading to `O(T^2)` on large stores), and `readablePathDirectories` (`internal/git/inspect.go:1114`) calls `os.Lstat` for every one of those `P` files.
3. Inside `readablePathDirectories`, `visitSubtree` (`internal/git/inspect.go:1032-1037`) calls `checkDirectoryReadable(full)` (open + `Readdirnames(1)` + close + `os.Lstat`) immediately followed by `os.ReadDir(full)` (a second open + full readdir + close), opening every directory under `archive/` twice.

### Fix Approach

- Add a single-pass helper on `*git.Repository` (for example `StatusPathsAndFlaggedIndex(paths []string, includeIgnored bool)`) that shares one `r.call`, one `validateRepositoryIndex`, and one refreshed `*C.git_index` across scoped status, directory readability checks, and `flaggedEntriesFromIndex(index)`, and use it in `Store.workingTopics`.
- Avoid passing unbounded `O(T)` per-file pathspec arrays to libgit2 in `StatusPaths` / `printTaskListing` / `Store.workingTopics`: above a small threshold (for example 32-64 literal paths), fall back to an unscoped or directory-scoped status scan (excluding `storage/` where appropriate) filtered in Go rather than passing hundreds or thousands of literal paths into `options.pathspec`.
- Merge `checkDirectoryReadable` and `os.ReadDir` inside `visitSubtree` (`internal/git/inspect.go:1032-1037`) so each directory is opened once while still verifying both read and execute (`Lstat(".")`) permissions.
- Add tests covering the single-pass `StatusPathsAndFlaggedIndex` path (including in `internal/git/config_cache_optimization_test.go`), wide-selection fallback parity (preserving unreadable-directory and `storage/` exclusion semantics), and `Store.workingTopics`.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*Status|Test.*Index|TestValidateIndexSingleApply'`
- `go test -race ./internal/store ./internal/cli -run 'Test.*Topic|Test.*Listing|Test.*Cleanup|Test.*Selected'`
