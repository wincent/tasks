# TASKS-373: Fix missing SSH revocation warning, stale TaskStore on launch, and PATH access check in src/cli/workflow.rs

Status: merged

## Description

Split from `TASKS-360` (#6, #7, #8) (Correctness audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `src/cli/workflow.rs:1720` (`publish_merge`)
- `src/cli/workflow.rs:2889-2907` (`find_executable_in_path`)
- `src/cli/workflow.rs:5484-5500` (`launch_pi_with_detached`)
- `src/cli/workflow.rs:2073-2076` (`merge_task_locked` refresh pattern)
- `src/process.rs:117-129` (`is_executable_regular_file` reference pattern)

## Problem

Three localized correctness bugs exist in `src/cli/workflow.rs`:

1. `publish_merge` (`line 1720`) passes `diag_out = None` to `verify_merge_signature`, silently suppressing the warning emitted by `verify_ssh_signature` (`src/signing.rs:471-477`) when a configured `gpg.ssh.revocationFile` is missing on disk.
2. `launch_pi_with_detached` (`lines 5484-5500`) reads `store.read_working(number)` and `store.config.default_target_branch` without refreshing `store` after acquiring `task_lock` (unlike `merge_task_locked`), so concurrent commits to `refs/heads/tasks` or multi-task launches (`tasks run N1 N2`) can act on a stale `head_id`/`config`/`checked_out` snapshot.
3. `find_executable_in_path` (`line 2901`) checks only `meta.permissions().mode() & 0o111 != 0` without `sys::is_executable_access(&candidate)`, allowing an un-executable file earlier in `PATH` (such as `0700` owned by another user) to mask a valid `pi` or `glow` binary later in `PATH`.

## Fix Approach

- Pass `Some(err)` as `diag_out` in `publish_merge` (`src/cli/workflow.rs:1720`).
- Refresh `store.head_id`, `store.config`, and `store.checked_out` from `TaskStore::open(opened, env)?` immediately after acquiring `task_lock` in `launch_pi_with_detached` (matching `merge_task_locked:2073-2076`).
- Add `&& crate::sys::is_executable_access(&candidate)` in `find_executable_in_path` (`src/cli/workflow.rs:2901`).
- Add regression tests verifying the `stderr` revocation-file warning on merge and refreshed task state on launch (avoiding `tests/merge_parity.rs` if placing tests so this stays conflict-free with sparse-merge work; e.g. in `tests/coverage_holes.rs` or `tests/pi_launcher_workflows.rs`).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
