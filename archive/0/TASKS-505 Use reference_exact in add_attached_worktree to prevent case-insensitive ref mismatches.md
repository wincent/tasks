# TASKS-505: Use reference_exact in add_attached_worktree to prevent case-insensitive ref mismatches

Status: merged

## Description

Split from `TASKS-491` (Finding 5).

## Problem

In `src/worktrees.rs:708` (`add_attached_worktree`), `branch` is resolved via `opened.repo.find_reference(branch)` instead of `crate::inspect::reference_exact(opened, branch)`. On case-insensitive filesystems (APFS/HFS+), if a differently cased loose ref exists (for example, `refs/heads/Task/demo-1` when `branch` is `refs/heads/task/demo-1`), `find_reference` silently resolves the wrong-cased ref's commit and materializes its tree while writing `ref: refs/heads/task/demo-1` to the new worktree's `HEAD`.

## Fix Approach

- In `src/worktrees.rs:708` (`add_attached_worktree`), replace `opened.repo.find_reference(branch)` with `crate::inspect::reference_exact(opened, branch)` and require `target.id` (rejecting symbolic refs and casing mismatches consistently with the rest of the codebase).
- Add a regression test in `tests/integration/worktrees.rs` (or unit test in `src/worktrees.rs`) verifying exact ref-name matching and symbolic-ref rejection in `add_attached_worktree`.

## Verification

- `bin/test` (including `cargo test --test integration worktrees` and full suite)
- `bin/vet`
- `bin/check-format`
