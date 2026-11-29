# TASKS-100: Optimize Status, readableDirectories, and filtered Reference iteration

Status: merged

## Description

Split from TASKS-81.

Two medium-impact repository inspection inefficiencies in `internal/git/` and `internal/cli/`:

- **Duplicate `Status()` / `readableDirectories()` walks and unused `tracked` index map** (`internal/git/remove.go:60-97`, `internal/git/inspect.go:370-465`, `internal/cli/command_cleanup.go:337-351`, `internal/cli/merge.go:533-554`): `RemoveWorktree` calls `repo.Status(!discardIgnored)` at `remove.go:88` and immediately calls `repo.RequireClean()` at `remove.go:95` (running `Status(false)` + `readableDirectories` a second time). Inside `readableDirectories` (`inspect.go:370-378`), when `includeIgnored == true`, it still iterates the full Git index to build `tracked` even though `tracked` is never read at line 390; when `includeIgnored == false`, the `parent := filepath.Dir(...)` loop walks all the way to root without breaking when `tracked[parent]` is already true. Also `cleanMergedWithPreview` (`command_cleanup.go:337-340`) loads `IndexEntries()` twice back-to-back.
- **Unfiltered full-repository reference iteration in `Repository.References(prefix)`** (`internal/git/inspect.go:107-138`, `internal/cli/destination.go:58-79`, `internal/cli/worktrees.go:160-165`, `internal/cli/command_cleanup.go:65,314`, `internal/cli/cleanup_branches.go:20`): `References(prefix)` uses unfiltered `C.git_reference_iterator_new`, iterating every tag and remote ref before checking `strings.HasPrefix`. `destination.tip` calls `repo.References(d.ref())` on every `run`, `go`, `pi`, `merge`, and cleanup item.

## Steps

1. In `RemoveWorktree` (`internal/git/remove.go:95`), replace `repo.RequireClean()` with `repo.RequireIdle()` (since cleanliness was already verified at line 88).
2. In `readableDirectories` (`internal/git/inspect.go:370-378`), skip building `tracked` when `includeIgnored == true`, hoist `C.git_index_entrycount(index)`, and `break` out of the `parent` loop once `tracked[parent]` is already true.
3. Combine the `AssumeValid`, `SkipWorktree`, and submodule checks in `cleanMergedWithPreview` (`internal/cli/command_cleanup.go:337-340`) into a single `IndexEntries()` call.
4. Update `Repository.References(prefix)` (`internal/git/inspect.go:107-138`) to use `C.git_reference_iterator_glob_new` with a properly glob-escaped `prefix + "*"` (or `C.git_reference_next_name` before opening matching refs) so unrelated namespaces (`refs/tags/*`, `refs/remotes/*`) are skipped, and cache `dest.tip()` per destination across a `cleanupTask` pass.
5. Add unit tests for `References(prefix)` with glob metacharacters in branch/ref names and verify all cleanup/remove/merge tests pass.
6. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
