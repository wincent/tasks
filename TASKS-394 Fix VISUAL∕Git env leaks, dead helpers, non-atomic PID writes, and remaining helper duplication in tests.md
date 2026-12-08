# TASKS-394: Fix VISUAL/Git env leaks, dead helpers, non-atomic PID writes, and remaining helper duplication in tests

Status: merged

## Description

Follow-up from the final read-only audit review at `HEAD` `ab6f38f5c5f1f1e4357ff4fcc7668d37ed183367`.

## References

- `tests/fixtures/mod.rs:2,21-43,172` (`#![allow(dead_code)]`, `SCRUBBED_ENV_VARS`, `scrub_isolated_env`, `dated_sig_env`)
- `tests/common/mod.rs:583` (`ProcessGroupGuard::with_pids`)
- `tests/integration/output_parity.rs:357-390` (`test_show_archived_worktree_missing_check_multi_and_editor_banners_parity`)
- `tests/integration/state_locking_parity.rs:14,231,278,308`
- `tests/integration/checkout_worktree_sh_parity.rs:43-86,802-835,908-950`
- `src/cli/workflow/parallel.rs:914-1015`
- `tests/integration/launch_lifecycle_parity.rs:25,45`, `tests/integration/pi_launcher_workflows.rs:23,46`, `tests/integration/show_glow.rs:12-40,324-331`, `tests/integration/cli_parity.rs:33-77,820-827`, `tests/integration/status_parity.rs:36-101`, `tests/integration/presentation_parity.rs:23-88`, `tests/integration/command_editor_parity.rs:14-31,948-955`, `tests/integration/cleanup_parity.rs:42-58`, `tests/integration/hardening_regressions.rs:38-50`

## Problem

1. `tests/fixtures/mod.rs::SCRUBBED_ENV_VARS` omits `VISUAL`, `EDITOR`, `GIT_CEILING_DIRECTORIES`, `GIT_DISCOVERY_ACROSS_FILESYSTEM`, `GIT_AUTHOR_DATE`, `GIT_COMMITTER_DATE`, and `GIT_CONFIG`. Setting `VISUAL=/nonexistent-visual-editor` deterministically fails `output_parity::test_show_archived_worktree_missing_check_multi_and_editor_banners_parity`.
2. `ProcessGroupGuard::with_pids` (`tests/common/mod.rs:583`) has 0 callers after `e77b45a`; `scrub_isolated_env` (`tests/fixtures/mod.rs:43`) and `dated_sig_env` (`tests/fixtures/mod.rs:172`) have 0 external callers; and `#![allow(dead_code)]` at `tests/fixtures/mod.rs:2` is obsolete now that `tests/fixtures/mod.rs` compiles in a single `tests/integration.rs` crate.
3. Remaining non-atomic PID writes and unguarded `sleep 60` background children in `tests/integration/state_locking_parity.rs:231,278,308`, `tests/integration/checkout_worktree_sh_parity.rs:802-835,908-950`, and `src/cli/workflow/parallel.rs:914-1015` risk parse races and leaked 60s background processes on assertion failure.
4. Duplicated helpers remain across `tests/integration/*.rs` (`run_tasks_in_pty` x3, `parse_bg_pid` x2, `seed_tasks_branch` and `setup_repo_with_task_body` spawning extra subprocesses, shadow `CliOpts` structs, and hand-rolled `wait_until` loops).

## Fix Approach

- Add `"VISUAL"`, `"EDITOR"`, `"GIT_CEILING_DIRECTORIES"`, `"GIT_DISCOVERY_ACROSS_FILESYSTEM"`, `"GIT_AUTHOR_DATE"`, `"GIT_COMMITTER_DATE"`, and `"GIT_CONFIG"` to `SCRUBBED_ENV_VARS` in `tests/fixtures/mod.rs`.
- Delete `ProcessGroupGuard::with_pids` from `tests/common/mod.rs`, narrow `scrub_isolated_env` and `dated_sig_env` to private `fn` in `tests/fixtures/mod.rs`, and remove `#![allow(dead_code)]` from `tests/fixtures/mod.rs` (preserving `#![deny(unsafe_code)]` per ADR-0014).
- Switch remaining PID-file writes in `state_locking_parity.rs`, `checkout_worktree_sh_parity.rs`, and `src/cli/workflow/parallel.rs` to atomic `printf '%s\n' ... > tmp && mv tmp target`, read via `read_pid_file`, and register every long-lived child/grandchild PID in `PidGuard`/`ProcessGroupGuard`.
- Consolidate `run_tasks_in_pty`, `parse_bg_pid`, and remaining duplicated init/`CliOpts`/`wait_until` helpers into `tests/fixtures/mod.rs` (migrating `checkout_worktree_sh_parity.rs` and `show_glow.rs` to `fixtures::init_tasks_repo` + `invoke_cli`).

## Verification

- `VISUAL=/nonexistent-visual-editor cargo test --test integration output_parity::test_show_archived_worktree_missing_check_multi_and_editor_banners_parity`
- `bin/test`
- `bin/vet`
- `bin/check-format`
