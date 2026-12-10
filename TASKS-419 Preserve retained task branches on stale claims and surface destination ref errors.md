# TASKS-419: Preserve retained task branches on stale claims and surface destination ref errors

Status: active

## Description

Origin: `TASKS-406` (Findings 6 and 9), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

1. In `ensure_task_worktree` (`src/cli/workflow/worktrees.rs:759-784`), the `if let Some(sb) = saved_branch { ... } else if retained_list.len() == 1 { ... } else if retained_list.len() > 1 { ... }` chain skips the `else if` arms whenever `claim-<N>.json` records a stale deleted branch name (for example after `tasks cleanup --apply`), causing `ensure_task_worktree` to ignore an existing unmerged retained branch for that task and fork a new branch from `base_id`. By contrast, `retained_task_branch` (`src/cli/workflow/worktrees.rs:143-154`) falls through when `saved_branch` is not found.
2. In `resolve_or_create_destination` (`src/cli/workflow/worktrees.rs:165-179`), line 166 discards `reference_exact(opened, &dest_ref)` errors with `if let Ok(found)`, collapsing APFS ref casing mismatches and I/O errors into misleading "does not exist" / "is missing" messages or deferring failure until after acquiring `merge.lock` (unlike `resolve_destination_tip` in `src/cli/workflow/merge.rs:116-128` and `resolve_destination_tip_uncached` in `src/cli/workflow/cleanup.rs:508-520`).

## Fix Approach

- In `ensure_task_worktree` (`src/cli/workflow/worktrees.rs:759-784`), only short-circuit when `saved_branch` matches an entry in `retained_list` (`if let Some((ret_branch, ret_id)) = saved_branch.and_then(|sb| retained_list.iter().find(|(b, _)| b == sb))`), otherwise fall through to the `retained_list.len() == 1` and `retained_list.len() > 1` arms.
- In `resolve_or_create_destination` (`src/cli/workflow/worktrees.rs:165-179`), match `reference_exact` errors explicitly and surface casing mismatches and non-NotFound read errors immediately.
- Add regression tests in `tests/integration/worktrees.rs` covering stale `claim-<N>.json` branch recovery with a live retained branch and ref casing-mismatch error propagation.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
