# TASKS-226: Route all git.Repository index validations through Repository.indexCache

Status: active

## Description

TASKS-218 (`976b7ec`) added `indexCache *indexFormatCache` to `git.Repository` (`internal/git/native.go:244`) and `(*Repository).validateRepositoryIndex` in `internal/git/index.go:246-255`, but only wired the four methods in `internal/git/index.go` (`AuditIndex`, `IndexEntries`, `FlaggedIndexEntries`, `EditIndexFile`).

The remaining 13 `*Repository` methods still call the package-level `validateRepositoryIndex(repo)` and silently bypass `r.indexCache`:

- `internal/git/detached_worktree.go:48`
- `internal/git/inspect.go:1673,1704,1745,1782,1822`
- `internal/git/worktree_config.go:217`
- `internal/git/native.go:896`
- `internal/git/merge.go:55,130,183`
- `internal/git/operation_safety.go:367,392,477`

## Fix Approach

- Update all 13 remaining `*Repository` call sites to invoke `r.validateRepositoryIndex(repo)`.
- Remove the standalone `validateRepositoryIndex(repo)` wrapper in `internal/git/index.go:242-244` so no `*Repository` method can accidentally bypass `r.indexCache`.
- Add a focused test in `internal/git/index_test.go` confirming that non-`index.go` `Repository` operations (for example `ValidateWorktreeContents` or `WorktreeStatus`) honor an injected `r.indexCache`.

## Verification

- Run `go test -race -count=1 ./internal/git`.
- Run `bin/vet` and `bin/check-format`.
