# TASKS-261: Validate base-tree conflicts before writing loose tree objects in Repository.EditTree

Status: merged

## Description

Follow-up from the final review of `6468cbf..82316d5` (`HEAD` `82316d54171a29d4f48d1d95fcf8a94a00b4ffa8`, Low severity).

In `internal/git/index.go:793`, `applyTreeEdits` recurses over child subtrees in sorted order and calls `applyTreeBuilderOps` (`git_treebuilder_write`) on each subtree before validating subsequent siblings against `baseTree`. If `edits` contains a valid nested change (for example `"aaa/new.txt"`) alongside a base-tree file/directory conflict on a later sibling (for example replacing existing directory `"zzz"` with a file, or creating `"zzz/child.txt"` under existing file `"zzz"`), loose tree objects for `"aaa"` are written to `.git/objects` before `EditTree` returns an error. The prior in-memory `git_index` implementation rejected all base-tree conflicts in memory before writing any ODB objects.

## Fix Approach

- Add a lightweight read-only validation pass in `internal/git/index.go` walking only the touched edit tree nodes against `baseTree` to verify file-vs-directory conflicts (and missing/type-mismatched existing tree entries) before invoking any `git_treebuilder_write` calls in `applyTreeEdits`.
- Preserve O(touched depth) performance (no full-tree scan, no reads of untouched sibling subtrees) and exact existing error messages.
- Add a unit test in `internal/git/index_test.go` verifying that an `EditTree` call combining a valid nested path (`"aaa/new.txt"`) with a later base-tree conflict (`"zzz"` or `"zzz/child.txt"`) fails without writing new loose objects into `.git/objects`.

## Verification

- Run `go test -race -count=1 ./internal/git -run 'Test.*EditTree'`.
- Run `bin/vet` and `bin/check-format`.
