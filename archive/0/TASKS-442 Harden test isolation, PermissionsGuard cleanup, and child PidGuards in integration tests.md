# TASKS-442: Harden test isolation, PermissionsGuard cleanup, and child PidGuards in integration tests

Status: merged

## Description

Follow-up from the final read-only audit sweep at `HEAD` `c8f7e02c589a383dee37abf9d5c5b285626a809d` (test reliability and ADR-0011 hygiene follow-ups).

## Problem

Four localized test-hygiene gaps were identified across the integration suite:

1. `tests/integration/merge.rs:2145,2229,2289` (`concurrent_metadata_update_during_pre_merge_commit_fails_cas_without_overwriting`): all three sub-cases call in-process `invoke(&repo, &home, &["merge", "1"])` while their `pre-merge-commit` hook runs bare `git -C ... add`/`commit`. Because `spawn_hook_streaming` only scrubs `AMBIENT_GIT_ENV_VARS`, the hook inherits the host's `HOME`, `XDG_CONFIG_HOME`, `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_PARAMETERS`, and `GIT_CONFIG_COUNT`, violating `docs/adrs/0011-test-suite-architecture-and-isolation.md`.
2. `tests/integration/signing.rs:176` (`ssh_verify_time_uses_utc_z_and_revocation_fails_closed`): sets `locked_dir` to `0o000` via raw `fs::set_permissions` and restores `0o700` manually at line `184` after calling `build_policy` (`parse_signing_policy(...).unwrap()`), so a panic leaves an undeletable `0o000` directory for `TempDir::drop`.
3. `tests/integration/tail.rs:187` (`tail_epipe_invalid_header_legacy_launch_and_infer_wrapper`) and `tests/fixtures/mod.rs:95` (`wait_child_exit`): spawns `tasks tail 1` without a `PidGuard`, and `wait_child_exit` panics on timeout without killing or reaping `child`, leaking a looping child process if EPIPE early-exit regresses or an assertion panics.
4. `tests/integration/pi_launcher_workflows.rs:582,656` (`tasks_run_parallel_waits_for_merge_lock_contention`, `tasks_run_parallel_waits_for_metadata_lock_contention`): spawns `tasks run --parallel` without a `PidGuard`/`ProcessGroupGuard`, so a timeout or panic before `wait_with_output()` drops the held lock while leaving child workers alive to race against `TempDir::drop`.

## Fix Approach

- In `tests/integration/merge.rs:2145,2229,2289`, run the three `merge 1` calls via `run_tasks_piped(&repo, &home, &["merge", "1"], &[])` (matching `merge_lock_not_held_across_pre_and_post_merge_hooks`) or explicitly isolate `HOME`/`GIT_CONFIG_*` inside the hook scripts.
- In `tests/integration/signing.rs:176`, replace raw `fs::set_permissions` with `PermissionsGuard::set_mode` and `restore_now`.
- In `tests/integration/tail.rs:187`, guard `child.id()` with `PidGuard`, and in `tests/fixtures/mod.rs:95` (`wait_child_exit`), kill and reap `child` on timeout before panicking.
- In `tests/integration/pi_launcher_workflows.rs:582,656`, guard the spawned `tasks run --parallel` child with `PidGuard` / `ProcessGroupGuard`.
- Preserve `#![deny(unsafe_code)]` on `tests/integration.rs` and `tests/fixtures/mod.rs` (`docs/adrs/0014-unsafe-rust-posture.md`).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
