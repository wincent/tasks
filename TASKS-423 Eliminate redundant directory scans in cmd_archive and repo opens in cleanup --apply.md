# TASKS-423: Eliminate redundant directory scans in cmd_archive and repo opens in cleanup --apply

Status: active

## Description

Origin: `TASKS-404` (Findings 1 and 5), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

1. In `cmd_archive` (`src/cli/mod.rs:1793-1795`), the `--query` loop calls `describe_task_activity(&state_dir, t, false)` per matched task, which calls `ActivityState::read(&state_dir)` (`fs::read_dir`) on every iteration (`O(N * M)` / `O(N^2)` scans; measured 170ms wall / 130ms sys on this repo with 1,824 files in `.git/tasks` and 150 matched tasks vs 21ms for `tasks check`).
2. In `CleanupPass::cleanup_integrated` (`src/cli/workflow/cleanup.rs:631-655`), `--apply` mode calls `list_checkouts_for_cleanup(self.opened, self.env)?` (opening every registered linked worktree via `open_fail_closed`) unconditionally at line 653 before calling `check_cleanup_integrated` (lines 524-550), even though `check_cleanup_integrated` immediately returns `Ok(true)` without using `entries` whenever `dest_tip == source` or `merge_base(dest_tip, source) == Some(source)`. On `B` merged branches and `W` linked worktrees this performs `O(B * W)` wasted repo opens.

## Fix Approach

- In `cmd_archive` (`src/cli/mod.rs:1793-1795`), read `ActivityState::read(&state_dir)` once before the loop and call `describe_task_activity_in_state(&activity_state, t, false)?.status` inside the loop, matching `list_tasks` (`src/cli/mod.rs:808,827`) and `cmd_tail` (`src/cli/mod.rs:2190,2193`).
- In `CleanupPass::cleanup_integrated` (`src/cli/workflow/cleanup.rs:631-655`), short-circuit when `dest_tip == source` or `opened.repo.merge_base(dest_tip, source) == Ok(Some(source))` before calling `list_checkouts_for_cleanup`, preserving invalid-worktree error precedence (`tests/integration/cleanup.rs:1226`).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
