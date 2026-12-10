# TASKS-439: Reject symlinked worktrees dir and fix dir-sync ordering in src/worktrees.rs

Status: active

## Description

Follow-up from the final read-only audit sweep at `HEAD` `c8f7e02c589a383dee37abf9d5c5b285626a809d` (completing `TASKS-411` / ADR-0008 and `TASKS-420` / ADR-0010 in `src/worktrees.rs`).

## Problem

1. While `list_worktrees` (`src/worktrees.rs:86-96`) rejects a symlinked or non-directory `<common_dir>/worktrees` entry via `fs::symlink_metadata`, `add_detached_worktree_with_committer` (`src/worktrees.rs:620-628`) never calls `list_worktrees` and passes `worktrees_parent` to `fs::create_dir_all`, which follows symlinks to existing directories and allows creating worktree admin files (`commondir`, `gitdir`, `HEAD`, `logs/HEAD`, `index`) outside `<common_dir>`. `add_attached_worktree` (`src/worktrees.rs:752-755`) uses the same `fs::create_dir_all` pattern.
2. In `sync_worktree_admin_dirs` (`src/worktrees.rs:985-1002`, called at lines `664` and `781`), both worktree creation paths create `abs_dest` via `fs::create_dir(&abs_dest)`, yet `sync_worktree_admin_dirs` omits `abs_dest.parent()` and syncs `wt_admin`, `worktrees_parent`, and `common_dir` before `abs_dest`. A crash after syncing `worktrees_parent` can leave a durable worktree registration pointing to a missing checkout directory or missing `<abs_dest>/.git`.

## Fix Approach

- Validate `<common_dir>/worktrees` via `fs::symlink_metadata` (requiring `meta.file_type().is_dir()` if present, or creating it with `fs::create_dir` when `NotFound`) before creating `abs_dest` or calling `prepare_parent` in both `add_detached_worktree_with_committer` and `add_attached_worktree`.
- In `sync_worktree_admin_dirs` (`src/worktrees.rs:985-1002`), sync `abs_dest` and `abs_dest.parent()` (when `Some`) before syncing `worktrees_parent` and `common_dir`.
- Add regression tests in `tests/integration/worktrees.rs` (and/or unit tests in `src/worktrees.rs`) verifying symlinked `<common_dir>/worktrees` rejection in `add_detached_worktree_with_committer` / `add_attached_worktree` and updated `sync_worktree_admin_dirs` durability behavior.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
