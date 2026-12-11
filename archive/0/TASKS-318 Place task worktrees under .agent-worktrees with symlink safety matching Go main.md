# TASKS-318: Place task worktrees under .agent-worktrees with symlink safety matching Go main

Status: merged
Topic: rust

## Description

Fix task checkout directory placement in src/cli/workflow.rs (default_task_worktree_dir, ensure_task_worktree) to match Go main (internal/cli/worktrees.go):

1. **Directory path:** Place auto-created task worktrees under `<parent(common_dir)>/.agent-worktrees/` (with the leading dot, matching Go's `plannedWorktreeParent` and global Git ignore conventions) instead of `agent-worktrees/` (which leaves an untracked `agent-worktrees/` directory in the primary checkout).
2. **Symlink & directory validation:** Match Go's `ensureWorktreeParent`: create `.agent-worktrees` with mode `0o755` if absent, then `symlink_metadata`-verify it is a real directory and not a symlink (failing closed otherwise).
3. **Unique checkout directory & branch naming:** Match Go's `createCheckout` collision-free directory naming under `.agent-worktrees/` while keeping `find_task_worktree` compatible with existing linked checkouts.
4. **Tests:** Add tests verifying `.agent-worktrees` creation, symlink refusal, and clean `git status` in the primary checkout. Verify with bin/check-format, bin/vet, and bin/test.

## Merged (2026-12-06T20:01:20Z)

Merged into `rust` at `9117a3936c22310fe7c8643e3fb943159f0329a5`.
