# TASKS-272: Clean up temporary detached merge worktrees in buildMerge on hook, signing, or cancellation failures

Status: active

## Description

Split from `TASKS-268` (Finding 3).

## Problem

In `internal/cli/merge.go:412-499` (`buildMerge`), a temporary detached linked worktree `.agent-worktrees/task-merge-<hex>` is created at line 412 with a deferred `repo.RemoveWorktree(scratch.Name, scratch.Paths, scratch.Head, false)` at line 417. Once `merge.MergeCleanIntoIndex(source.Head.ID)` succeeds (line 427), `scratch` holds staged merge changes and `MERGE_HEAD` (and `MERGE_MSG` after line 441). If any subsequent step fails before `scratch.Head.ID = id` and `merge.CleanupOperation()` (lines 489-493) -- such as `pre-merge-commit`, `prepare-commit-msg`, or `commit-msg` hook failure, a non-regular `MERGE_MSG`, GPG/SSH signing failure, or context cancellation -- `buildMerge` returns early without cleaning up the scratch merge state. The deferred `repo.RemoveWorktree` then fails because `StatusAndIndexAudit` and `RequireIdle` see the staged merge result and `MERGE_HEAD`, printing `Kept temporary merge checkout ...` and leaking a registered Git worktree under `.agent-worktrees/task-merge-*` and `.git/worktrees/task-merge-*`. Because `tasks cleanup --apply` (`internal/cli/command_cleanup.go:113-124`) only inspects worktrees on `refs/heads/task/<prefix>-<n>*` branches, detached scratch worktrees are never reclaimed.

## Approach

- In `internal/cli/merge.go` (`buildMerge`), track whether `MergeCleanIntoIndex` has run and whether `buildMerge` completed cleanly (`committed` / `return id, nil`).
- On early error returns after `MergeCleanIntoIndex` succeeded (and before `tx.Commit()` / `CleanupOperation()`), inspect `scratch` (using `destinationChanges`-equivalent status checks) to verify that no hook introduced unexpected unstaged, untracked, or conflicted files beyond the clean staged merge state.
- When only clean merge state is present, clear `MERGE_HEAD`/`MERGE_MSG` (`merge.CleanupOperation()`) and restore `scratch`'s index and working tree back to `base` (using existing `internal/git` checkout/reset primitives, respecting sparse/encoding safety) so the deferred `repo.RemoveWorktree` cleanly removes the temporary worktree.
- When a hook modified or added unexpected files in `scratch`, keep the existing fail-safe behavior of preserving `scratch` and reporting `Kept temporary merge checkout ...`.
- Add focused tests (e.g. in `internal/cli/hooks_test.go`) covering: (1) a rejecting `pre-merge-commit` / `commit-msg` hook removes the temporary `task-merge-*` worktree and leaves no `.agent-worktrees/task-merge-*` or `.git/worktrees/task-merge-*` residue, and (2) a hook that leaves an untracked or unstaged edit in the scratch worktree still preserves it.

## Verification

- `go test -count=1 ./internal/cli`
- `bin/vet`
- `bin/check-format`
