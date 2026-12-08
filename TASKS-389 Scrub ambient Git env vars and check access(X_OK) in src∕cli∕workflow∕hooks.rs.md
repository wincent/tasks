# TASKS-389: Scrub ambient Git env vars and check access(X_OK) in src/cli/workflow/hooks.rs

Status: active

## Description

Follow-up from the final read-only audit review at `HEAD` `ab6f38f5c5f1f1e4357ff4fcc7668d37ed183367`.

## References

- `src/cli/workflow/hooks.rs:39-57` (`spawn_hook_streaming`)
- `src/cli/workflow/hooks.rs:112` (`run_hook_if_present_streaming`)
- `src/cli/workflow/parallel.rs:45-47` (`find_executable_in_path` reference pattern)
- `src/process.rs:124` (`is_executable_regular_file` reference pattern)
- `tests/integration/merge_parity.rs` (`test_all_four_merge_hooks_streaming_abort_and_post_merge_semantics`)

## Problem

1. `spawn_hook_streaming` executes Git hooks in `workdir` (including temporary merge checkouts and linked worktrees) without clearing inherited `GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR`, `GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`, or `GIT_ALTERNATE_OBJECT_DIRECTORIES`. When ambient `GIT_DIR`/`GIT_WORK_TREE` are set (e.g., running `tasks merge` from inside another Git hook, or running `GIT_DIR=/nonexistent GIT_WORK_TREE=/nonexistent cargo test`), `pre-merge-commit` fails with `fatal: not a git repository`.
2. Missed sibling of `TASKS-373`: `run_hook_if_present_streaming` (`line 112`) checks only `meta.permissions().mode() & 0o111 == 0` without `!crate::sys::is_executable_access(&hook)`, so a hook owned by another user with `0700`/`0750` or denied execute via ACL fails with `EACCES` on spawn instead of being skipped like Git (`access(X_OK)`).

## Fix Approach

- In `spawn_hook_streaming`, remove ambient `GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR`, `GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`, and `GIT_ALTERNATE_OBJECT_DIRECTORIES` on `cmd` so hooks running in `workdir` discover the target checkout's Git directory rather than an ambient override.
- Add `|| !crate::sys::is_executable_access(&hook)` to the executability guard at `src/cli/workflow/hooks.rs:112`.
- Add a regression test in `tests/integration/merge_parity.rs` (or verify `test_all_four_merge_hooks_streaming_abort_and_post_merge_semantics`) confirming merge hooks succeed when ambient `GIT_DIR`/`GIT_WORK_TREE` are set.

## Verification

- `GIT_DIR=/nonexistent-git-dir GIT_WORK_TREE=/nonexistent-work-tree cargo test --test integration merge_parity::test_all_four_merge_hooks_streaming_abort_and_post_merge_semantics`
- `bin/test`
- `bin/vet`
- `bin/check-format`
