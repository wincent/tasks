# TASKS-377: Remove dead duplicate hook and cleanup functions, unused shims, and redundant startup open in src/cli/workflow.rs

Status: active

## Description

Split from `TASKS-362` (#3, #4, #7, #11) and `TASKS-358` (#6) (Dead-code and Performance audits at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `src/cli/workflow.rs:1088-1129` (`run_hook_if_present` vs `run_hook_if_present_streaming`)
- `src/cli/workflow.rs:1972-2021` (`merge_task`, `merge_task_with_presentation`)
- `src/cli/workflow.rs:4376-4413` (`run_watch_engine`)
- `src/cli/workflow.rs:6198-6200` (`abbreviate_home`)
- `src/cli/workflow.rs:6587-6596`, `src/cli/workflow.rs:7565-7634` (`CleanupCandidate`, `find_cleanup_candidates`)
- `tests/cli_parity.rs:908,962-984`, `tests/coverage_holes.rs:370,490,661,677`, `tests/hardening_regressions.rs:1917`

## Problem

`src/cli/workflow.rs` retains two dead duplicate production implementations kept alive solely by tests (so those tests exercise dead code rather than production paths), two dead `pub` shims, and one redundant startup store open:

1. `run_hook_if_present` (`lines 1088-1129`) has zero production callers (all production hooks call `run_hook_if_present_streaming`), yet tests in `tests/cli_parity.rs:962-984` and `tests/coverage_holes.rs:370` only call `run_hook_if_present`.
2. `find_cleanup_candidates` (`lines 7565-7634`) and `CleanupCandidate` (`lines 6587-6596`) have zero production callers (`cmd_cleanup` uses `run_cleanup`), and are called only in `tests/coverage_holes.rs`, `tests/cli_parity.rs`, and `tests/hardening_regressions.rs`.
3. `pub fn abbreviate_home` (`line 6198`) has zero callers anywhere.
4. `pub fn merge_task_with_presentation` (`line 1992`) is called solely by test wrapper `merge_task` (`line 1972`), while `cmd_merge` calls `merge_task_with_presentation_and_cwd` directly.
5. `run_watch_engine` (`lines 4376-4413`) opens `initial_store = TaskStore::open(&initial_opened, env)?` solely to copy `prefix`, drops it, and immediately calls `TaskStore::open(&opened, env)` again on the first loop iteration before waiting.

## Fix Approach

- Delete `run_hook_if_present` and point `tests/cli_parity.rs:962-984` and `tests/coverage_holes.rs:370` directly at `run_hook_if_present_streaming`.
- Delete `CleanupCandidate` and `find_cleanup_candidates` and update `tests/coverage_holes.rs`, `tests/cli_parity.rs`, and `tests/hardening_regressions.rs` to assert against `run_cleanup(..., apply = false, ...)`.
- Delete `abbreviate_home`, inline the `cwd` derivation into `merge_task` to call `merge_task_with_presentation_and_cwd` directly, and delete `merge_task_with_presentation`.
- Reuse `initial_store` on the first iteration of `run_watch_engine` so `TaskStore::open` is not called twice on startup.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
