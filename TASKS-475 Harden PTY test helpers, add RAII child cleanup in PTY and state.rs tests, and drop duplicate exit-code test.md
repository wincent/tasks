# TASKS-475: Harden PTY test helpers, add RAII child cleanup in PTY and state.rs tests, and drop duplicate exit-code test

Status: active

## Description

Source: `TASKS-456` (Test Suite Findings 1 and 9; plus `ChildGuard::try_wait` for Finding 7).

## Problem

1. `tests/integration/status.rs:736-789` (`run_pty_watch`) leaves the PTY master blocking, making the `Instant::now() > deadline` `SIGKILL` guard at line 771 unreachable if the child stalls, and omits `ChildGuard`.
2. `tests/integration/parallel.rs:739-805` duplicates PTY setup inline, aborts draining on transient `EINTR` (`Err(_) => break` at line 761), and leaves both `child` (line 743) and `term_child` (line 898) unguarded by `ChildGuard`.
3. `SplitPtyChild` (`tests/fixtures/mod.rs:248-280`) has no `Drop` implementation to terminate/reap the child and join reader threads on early panic (forcing a manual `PidGuard` in `tests/integration/show_glow.rs:216` and risking leaks in `tests/integration/launch_lifecycle.rs:177, 238`), and `run_tasks_pty_prompt` (`tests/fixtures/mod.rs:457-498`) has no read timeout.
4. `state_lock_lend_cloexec_persists_in_child_process_after_parent_drop` (`src/state.rs:807-843`) spawns an infinite-loop `/bin/sh` child without `crate::test_common::PidGuard` and hand-rolls a 200x10ms sleep loop instead of `crate::test_common::wait_until`.
5. `tests/integration/launch_lifecycle.rs:281-290` (`tasks_run_propagates_nonzero_exit_code`) is strictly subsumed by `tests/integration/pi_launcher_workflows.rs:181-189`.

## Fix Approach

- In `tests/fixtures/mod.rs` (preserving `#![deny(unsafe_code)]`, using `common::set_nonblocking` and `ChildGuard`): add RAII `Drop` cleanup to `SplitPtyChild`, add a bounded non-blocking timeout to `run_tasks_pty_prompt`, add a `try_wait` accessor on `ChildGuard`, and add a shared drain-after-signal PTY helper that waits for a sentinel under a non-blocking deadline, signals/runs a caller hook, and drains `master` to EOF/`EIO` while retrying `EINTR`.
- Migrate `tests/integration/status.rs:736-789` and `tests/integration/parallel.rs:739-805` onto the shared PTY helper, wrap `parallel.rs:898` `term_child` in `ChildGuard`, and remove the now-redundant manual `PidGuard` in `tests/integration/show_glow.rs:216`.
- Guard `src/state.rs:807` with `crate::test_common::PidGuard` and replace lines 821-826 with `crate::test_common::wait_until`.
- Delete duplicate test `tests/integration/launch_lifecycle.rs:281-290`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
