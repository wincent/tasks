# TASKS-299: Memoize cleanupIntegrated results during tasks cleanup preview

Status: active

## Description

Eliminate duplicate full 3-way `cleanupIntegrated` merges during `tasks cleanup` preview mode, identified in the performance audit (`TASKS-283`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`.

## Problem

In `cleanupTask` (`internal/cli/command_cleanup.go:115, 130`), when a linked task worktree is retained during preview (`!apply`) -- for example because its branch is unmerged, dirty, or contains `cwd` -- the worktree loop invokes `cleanupIntegrated(repo, entry.Head.ID, base, dest, pass)` (`command_cleanup.go:917`), which fails `IsAncestor`, opens the destination checkout, creates a quarantine ODB, and executes a full 3-way merge (`MergeWouldKeepTree`). The branch loop immediately afterward (`cleanup_branches.go:25`) invokes `cleanupIntegrated` a second time for the exact same `(ref.ID, tip, dest)`, doubling full 3-way merge work in preview mode (`336.9 ms` for 20 merges instead of 10 on a 5,000-file repo with 10 unmerged worktrees).

## Fix Approach

- Add a small preview-only map on `cleanupPass` in `internal/cli/command_cleanup.go` (active strictly when `!p.apply`, preserving ADR-0009's fresh-recheck invariant on `--apply`) memoizing `cleanupIntegrated` results by `(source, tip, dest)` within a single preview pass.
- Do not cache errors or share state across calls, and keep `--apply` completely uncached.
- Add a regression test in `internal/cli/cleanup_destination_test.go` verifying that preview reuses the `cleanupIntegrated` result for a kept worktree + branch while `--apply` still re-checks fresh state.

## Verification

- `go test -count=1 ./internal/cli`
- `bin/test`, `bin/vet`, `bin/check-format`
