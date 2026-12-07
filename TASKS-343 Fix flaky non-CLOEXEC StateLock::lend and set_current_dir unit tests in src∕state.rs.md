# TASKS-343: Fix flaky non-CLOEXEC StateLock::lend and set_current_dir unit tests in src/state.rs

Status: merged
Topic: rust

## Description

Recent `tasks run` sessions on the `rust` branch hit 20 intermittent unit test failures across 11 sessions in `src/state.rs`:

- `state::tests::state_lock_lend_preserves_flock_across_parent_drop_and_is_non_cloexec_and_readonly` (14 failures across 9 sessions)
- `state::tests::state_lock_lend_persists_in_child_process_after_parent_drop` (6 failures across 6 sessions)

All production callers (`src/cli/workflow.rs` and `src/cli/mod.rs`) already migrated to `StateLock::lend_cloexec()` in TASKS-332, leaving non-`CLOEXEC` `StateLock::lend()` (`libc::dup` without `FD_CLOEXEC`) called only by these two unit tests. Because `cargo test --lib` runs unit tests concurrently in one process, any sibling test that spawns a child process (`git`, `/bin/sh`, etc.) while a non-`CLOEXEC` lent FD is open inherits the descriptor and keeps the `flock` held after the test drops its handle or waits for its own child.

In the same test module, `atomic_write_and_batch_succeed_for_bare_relative_paths` calls `std::env::set_current_dir(tmp.path())`, mutating process-global `cwd` in the multi-threaded unit test runner and creating a race with sibling tests.

## Scope & Required Changes

- **Remove dead non-`CLOEXEC` `StateLock::lend()` and eliminate `unsafe` from `lend_cloexec()`**:
  - Remove `StateLock::lend()` in `src/state.rs` (no production callers remain), or rename `lend_cloexec()` to `lend()` if preferred, updating doc comments in `src/state.rs` and `src/cli/workflow.rs`.
  - Replace the manual `unsafe { libc::fcntl(..., F_DUPFD_CLOEXEC, 0) }` + `File::from_raw_fd` in `StateLock::lend_cloexec()` with safe `file.try_clone()`, which uses `F_DUPFD_CLOEXEC` on Unix and complies with ADR-0014.
- **Fix the two `state_lock_lend_*` tests in `src/state.rs`**:
  - Update `state_lock_lend_preserves_flock_across_parent_drop_and_is_non_cloexec_and_readonly` (renaming as appropriate) to exercise `lend_cloexec()` and assert `FD_CLOEXEC` IS set on the parent duplicate, alongside read-only preservation, `flock` survival across parent `StateLock` drop, release on lent-handle drop, shared lock lending, and explicit `release()`.
  - Update `state_lock_lend_persists_in_child_process_after_parent_drop` to use `lend_cloexec()` and clear `FD_CLOEXEC` only in the intended child's `pre_exec` hook (or via the production spawn path) so unrelated concurrent child spawns in `cargo test --lib` can never inherit the lock FD.
- **Isolate `atomic_write_and_batch_succeed_for_bare_relative_paths` from process-global `cwd` races**:
  - Move `atomic_write_and_batch_succeed_for_bare_relative_paths` out of the shared multi-threaded unit test runner (e.g., into a dedicated integration test binary, or by spawning a child process / single-threaded test target) so no unit test mutates process-global `cwd` via `std::env::set_current_dir`.

## Verification

- Run `bin/check-format`, `bin/vet`, and `bin/test`.
- Stress-test `cargo test --lib` across repeated runs (e.g. 20x in a loop) to confirm zero flakes in `state::tests::*`.
