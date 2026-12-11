# TASKS-463: Re-verify candidate ticket cleanliness and destination under lock in tasks cleanup --apply

Status: active

## Description

Source: `TASKS-455` (Correctness Finding 2; also avoids adding redundant under-lock `TaskStore::open` noted in `TASKS-453` Finding 2a).

## Problem

In `src/cli/workflow/cleanup.rs`, `run_cleanup` selects each candidate's destination via `pass.select_destination(n)` before acquiring locks. Inside `clean_merged_worktree` (`src/cli/workflow/cleanup.rs:823-858`) and `clean_merged_branch` (`src/cli/workflow/cleanup.rs:890-908`), `--apply` pins `refs/heads/tasks == selected.metadata` via `RefTransaction` and calls `pass.require_unrecorded_destination_apply`, but never re-verifies task `n`'s own ticket file in a checked-out `tasks/` worktree. An uncommitted `Topic:` edit, conflict marker, or untracked ticket file for `n` introduced between `select_destination` and lock acquisition leaves `refs/heads/tasks` unchanged, allowing `cleanup --apply` to delete a worktree or branch against a stale destination (violating ADR-0009, unlike `auto_remove_merged_checkout` in `src/cli/workflow/merge.rs:1046-1055`).

## Fix Approach

- Pass `number` to `clean_merged_branch` and, inside both `clean_merged_worktree` and `clean_merged_branch` after acquiring `_metadata_lock` and `RefTransaction`, open a fresh `TaskStore` once under lock and use that same `fresh_store` to both re-run `cleanup_destination_with_store(&fresh_store, number)` (rejecting removal if the re-verified `CleanupTarget` differs from `selected` or fails cleanliness/destination validation) and perform the `require_unrecorded_destination_apply` checks (avoiding a second under-lock `TaskStore::open`).
- Add integration tests in `tests/integration/cleanup.rs` verifying that an uncommitted `Topic:` edit (or dirty ticket) introduced between destination selection and `--apply` lock acquisition causes both worktree and branch cleanup to fail closed without deleting the candidate.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
