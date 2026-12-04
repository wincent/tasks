# TASKS-294: Remove dead Repository.RequireClean and sparsePatterns.includes in internal/git

Status: active

## Description

Remove two dead production methods in `internal/git` kept alive only by same-package tests, identified in the dead-code audit (`TASKS-287`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`.

## Problem

1. `(*git.Repository).RequireClean` (`internal/git/merge.go:232-244`) has zero production callers anywhere in the repository (all production `RequireClean` calls target `(*store.Store).RequireClean` in `internal/store/commit.go:75`). Its only 5 callers are test assertions in `internal/git/merge_test.go` (lines 60, 117, 255, 523) and `internal/git/sparse_test.go` (line 1123).
2. `sparsePatterns.includes` (`internal/git/sparse_patterns.go:165-186`) has zero production callers; production code (`internal/git/sparse.go:861`) exclusively uses `(*sparseMatcher).includes` via `newSparseMatcher`. Its only 11 callers are in `internal/git/sparse_test.go` (lines 92, 97, 108, 114, 163, 168, 211, 216, 246, 1539), which already defines a dedicated test oracle `referenceSparseIncludes` at line 1538.

## Fix Approach

- Remove `(*Repository).RequireClean` from `internal/git/merge.go` and replace the 5 test assertions in `internal/git/merge_test.go` and `internal/git/sparse_test.go` with a small unexported test helper in `internal/git/*_test.go` (keeping `(*Repository).Status` intact for its 26 existing test callers across `internal/git`, `internal/store`, and `internal/cli`, or consolidating only if cleanly warranted).
- Remove `sparsePatterns.includes` from `internal/git/sparse_patterns.go` and update `internal/git/sparse_test.go` to test `newSparseMatcher(rules).includes(...)` directly against `referenceSparseIncludes`.

## Verification

- `go test -count=1 ./internal/git`
- `bin/test`, `bin/vet`, `bin/check-format`
