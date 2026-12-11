# TASKS-292: Avoid mutating unrelated saved sessions on branch-only merge failure

Status: merged

## Description

Fix a session-state bug on the `mergeWork` failure path identified in the correctness audit (`TASKS-285`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`.

## Problem

In `internal/cli/merge.go:129-151` (`mergeWork`), when `publishMerge` fails, `saved` is reset only if `saved == nil || (source.Paths.WorkDir != "" && source.Paths.WorkDir != saved.Worktree)`. When merging a retained task branch that has no active worktree (`source.Paths.WorkDir == ""`) while a stale `claim-<n>.json` exists from an earlier cleaned-up checkout (possibly on a different branch), `saved` retains the deleted checkout's `Worktree`, `Branch`, and `SessionFile`. Lines 139-147 then print `Checkout: <deleted-worktree>; session: <old-session>` and call `writeTaskSession(directory, n, *saved)`, writing the merge failure `Reason` into both `claim-<n>.json` and the old checkout's `checkout-<hash>.json`. By contrast, the success path at `internal/cli/merge.go:163` checks `saved.Branch == "" || saved.Branch == source.Head.Branch`.

## Fix Approach

- In `internal/cli/merge.go:129-151` (`mergeWork`), reset `saved` on merge failure whenever `source.Paths.WorkDir == ""` or `(saved.Branch != "" && saved.Branch != source.Head.Branch)`, keeping `saved.Worktree` empty when there is no active checkout for the failing branch so unrelated stale checkout records are neither printed nor mutated.
- Add a regression test in `internal/cli/workflow_test.go` (or alongside existing `mergeWork` / branch-only merge tests) verifying that a failing branch-only merge leaves an unrelated stale saved checkout session untouched and does not print the deleted worktree path.

## Verification

- `go test -count=1 ./internal/cli`
- `bin/test`, `bin/vet`, `bin/check-format`
