# TASKS-537: Move test-only default-argument shims out of src/ into tests/fixtures/mod.rs

Status: merged

## Description

## Problem

Seven thin `pub` default-argument convenience wrappers in `src/` have zero production callers reachable from `src/main.rs` and exist solely for integration tests in `tests/integration/*.rs`:

- `src/cli/workflow/cleanup.rs:1025` (`apply_cleanup`; production calls `run_cleanup`)
- `src/cli/workflow/merge.rs:1152` (`merge_task`; production calls `merge_task_with_presentation_and_cwd`)
- `src/cli/workflow/parallel.rs:367` (`launch_parallel_runs`; production calls `launch_parallel_runs_with_stdout_status`)
- `src/cli/workflow/status.rs:368, 87` (`build_status_report` and `StatusReportResult::joined_error`; production calls `build_status_report_with_errors`)
- `src/cli/workflow/worktrees.rs:687` (`find_task_worktree`; production calls `find_checkout`)
- `src/cli/workflow/watch.rs:382` (`WatchStateCollector::new`; production calls `WatchStateCollector::with_scope`)
- `src/inspect.rs:1808` (`remove_worktree`; production calls `remove_worktree_with_cwd` / `remove_worktree_with_config`)

Keeping uncalled `pub` shims in `src/` hides them from `rustc`/`clippy` dead-code checks and risks integration tests exercising legacy wrappers instead of canonical production entrypoints. (`TaskStore::commit_changes` and `add_detached_worktree_with_committer` are intentionally kept in `src/` as narrow library seams wrapping internal helpers.)

## Fix Approach

- Move the seven pure default-argument shims (or thin helper equivalents delegating directly to the canonical production entrypoints) from `src/` into `tests/fixtures/mod.rs`, remove the unused `pub` shims and re-exports from `src/cli/workflow/{mod,cleanup,merge,parallel,status,worktrees,watch}.rs` and `src/inspect.rs`, and update integration test call sites in `tests/integration/*.rs`.
- Preserve `#![deny(unsafe_code)]` on `tests/fixtures/mod.rs` and `tests/integration.rs`, and keep all test assertions unchanged.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
