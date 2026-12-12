# TASKS-485: Narrow internal helpers in tests/fixtures/mod.rs and harden cleanup TOCTOU lock checks

Status: active

## Description

Follow-up from the final review sweep (`55e1ca0953b0b2fa67491daac9321424a455da28..676d9b2838f8f8289abefc73da80f94a1a551a05`, `TASKS-459`..`TASKS-483`).

## Problem

1. After `TASKS-475` migrated `tests/integration/status.rs` and `tests/integration/parallel.rs` onto the shared PTY runner, four helpers in `tests/fixtures/mod.rs` have zero callers outside `tests/fixtures/mod.rs` while remaining `pub fn`: `open_pty_pair` (line 228), `drain_pty_master` (line 237), `run_tasks_stdout_pty_status` (line 897), and `run_git_env_with_home` (line 1000).
2. `cleanup_apply_re_verifies_uncommitted_ticket_edits_under_lock` in `tests/integration/cleanup.rs` (added by `TASKS-463` prior to `TASKS-475`/`TASKS-480`) waits only on `task_lock.exists()` + a 100ms sleep in Cases 2 (`lines 2234-2244`) and 4 (`lines 2353-2365`) without polling `probe_lock_held` via `wait_until` or checking `child.try_wait()`, and includes redundant `sleep(20ms)` calls immediately before `wait_until(..., || probe_lock_held(&merge_lock_path))` in Cases 1 (`line 2173`) and 3 (`line 2300`).

## Fix Approach

- Narrow `open_pty_pair`, `drain_pty_master`, `run_tasks_stdout_pty_status`, and `run_git_env_with_home` in `tests/fixtures/mod.rs` from `pub fn` to `fn` (keeping return-type structs `SplitPtyChild`, `PtyRunOutput`, and `EntryMeta` `pub`).
- In `tests/integration/cleanup.rs`, replace `task_lock.exists()` + sleep in Cases 2 and 4 with `wait_until(..., || probe_lock_held(&task_lock).unwrap_or(false))`, assert `child.try_wait().unwrap().is_none()` before releasing `held_meta` (matching `cleanup_apply_waits_for_transient_metadata_lock` at lines 1990-2058), and remove the redundant `sleep(20ms)` calls at lines 2173 and 2300.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
