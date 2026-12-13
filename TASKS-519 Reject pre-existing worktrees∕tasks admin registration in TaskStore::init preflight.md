# TASKS-519: Reject pre-existing worktrees/tasks admin registration in TaskStore::init preflight

Status: active

## Description

Follow-up from the final review sweep of `TASKS-495`..`TASKS-515` (`a24f3875..b065aed2`, follow-up to `TASKS-501`).

## Problem

In `src/store/bootstrap.rs:263`, `TaskStore::init`'s obstruction preflight checks `worktree_path` (`<parent(common_dir)>/tasks`) and `ensure_tasks_not_checked_out_elsewhere`, which checks that no registered worktree is invalid or checked out to `refs/heads/tasks`. However, when `checkout_worktree` is `true` and `worktree_path` does not exist, it does not check whether a valid unrelated worktree already occupies the admin registration `<common_dir>/worktrees/tasks` (for example, `git worktree add ../other/tasks main`). In that case, `TaskStore::init` commits `refs/heads/tasks` via `tx.commit()` and then fails in `ensure_checkout_locked` -> `add_attached_worktree(..., "tasks", ...)` (`src/worktrees.rs:802`) with `"worktree registration already exists"`, leaving `refs/heads/tasks` already created.

## Fix Approach

- In the `NotFound` arm of `TaskStore::init`'s preflight (`src/store/bootstrap.rs:263`), inspect `opened.common_dir.join("worktrees").join("tasks")` with `fs::symlink_metadata` and reject any pre-existing registration (or non-`NotFound` error) before creating `refs/heads/tasks`.
- Add a unit test in `src/store/bootstrap.rs` verifying that `TaskStore::init(..., checkout_worktree: true)` fails before creating `refs/heads/tasks` when `<common_dir>/worktrees/tasks` is already occupied by an unrelated worktree.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
