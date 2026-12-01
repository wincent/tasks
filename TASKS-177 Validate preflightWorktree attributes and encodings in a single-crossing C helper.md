# TASKS-177: Validate preflightWorktree attributes and encodings in a single-crossing C helper

Status: blocked

## Description

Split from TASKS-167 (Performance audit round 2 of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d`, Finding 1).

### Problem

`preflightWorktree` (`internal/git/worktree_config.go:46-65`) runs on every `Repository.AddWorktree` (`tasks run`, `tasks pi`, `tasks go`, `tasks init`), every `Repository.AddDetachedWorktree` / `AddDetachedWorktreeWithCommitter` (every non-fast-forward `tasks merge`), and `ValidateProspectiveWorktreeContents`.

Even though `withProspectiveWorktreeView` -> `withAttributeTree` (`internal/git/operation_safety.go:107-123`) has already loaded the target `tree` into an in-memory `git_index`, `preflightWorktree` still:
1. Calls `changedOperationPaths(repo, nil, tree)` (`operation_safety.go:160-179`), diffing an empty tree against all `N` tracked files and copying all `N` path strings across cgo.
2. Loops over all `N` paths in Go in `validateOperationPaths` (`operation_safety.go:67-103`), allocating/freeing two C strings per file (`path` and `"filter"`) and crossing cgo per file.
3. Loops over all `N` paths again in `validateIndexContent` (`operation_safety.go:276-299`), allocating another `C.CString(path)`, performing an `O(log N)` `git_index_get_bypath` lookup, and crossing cgo into `task_encoding_validate_blob`.

On a 10,000-file repository, this produces ~80,000 cgo crossings, 30,000 `C.CString`/`free` pairs, and 10,000 binary searches before checkout starts.

### Fix Approach

- Following ADR-0012's single-crossing C-helper pattern, add a focused C helper that iterates the already-populated in-memory `git_index` directly via `git_index_entrycount` / `git_index_get_byindex`, validates literal path rules, and queries both `"filter"` and `"working-tree-encoding"` via `git_attr_get_many` in one pass.
- Only look up `filter.<driver>.smudge`/`process` config or validate blob encoding when the corresponding attribute is actually set (returning the exact same error messages and semantics as `validateOperationPaths` + `validateIndexContent`).
- Verify with both `-race` and `GOEXPERIMENT=cgocheck2` per ADR-0012, and confirm all existing prospective-worktree, filter-safety, and encoding tests pass.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*Prospective|Test.*Worktree|Test.*Encoding|Test.*OperationSafety|Test.*Filter'`
