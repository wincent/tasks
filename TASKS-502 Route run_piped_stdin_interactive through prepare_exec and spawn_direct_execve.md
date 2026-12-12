# TASKS-502: Route run_piped_stdin_interactive through prepare_exec and spawn_direct_execve

Status: merged

## Description

Split from `TASKS-490` (Finding 5).

## Problem

In `src/process.rs:523-552` (`run_piped_stdin_interactive`, line 538; called for `glow` from `src/cli/mod.rs:1030`), the child process is spawned via `std::process::Command::new(program).spawn()`, which uses `execvp` and silently falls back to `/bin/sh` on `ENOEXEC`. Every other non-hook runner in `src/process.rs` (`run_captured`, `run_interactive_inner`, `run_group_piped_stdout`) enforces direct `execve` via `sys::spawn_direct_execve` per `docs/adrs/0014-unsafe-rust-posture.md`.

## Fix Approach

- Route `run_piped_stdin_interactive` (`src/process.rs:523-552`) through `prepare_exec` and `sys::spawn_direct_execve` with `stdin: Stdio::piped()`, `stdout: Stdio::inherit()`, `stderr: Stdio::inherit()`, and `new_session: false`.
- Keep existing stdin write/broken-pipe handling and exit-status reporting intact.
- Add a unit test in `src/process.rs` confirming `run_piped_stdin_interactive` rejects an executable script lacking a `#!` shebang (`ENOEXEC`) rather than falling back to `/bin/sh`, while continuing to pipe stdin normally to valid executables.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
