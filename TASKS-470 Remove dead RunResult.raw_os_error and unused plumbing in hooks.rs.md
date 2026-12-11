# TASKS-470: Remove dead RunResult.raw_os_error and unused plumbing in hooks.rs

Status: active

## Description

Source: `TASKS-457` (Dead Code Finding 3).

## Problem

`RunResult.raw_os_error: Option<i32>` (`src/process.rs:239`, populated at lines 258, 269, 298, 332, 340) has zero production or integration-test readers since `run_hook_if_present_streaming` moved `ENOEXEC` handling into `spawn_hook_streaming` (`src/cli/workflow/hooks.rs:134`). `src/cli/workflow/hooks.rs` still propagates `raw` from `child.wait()` (line 90) into synthetic `RunResult` literals (lines 154, 164, 174) passed only to `format_failure` (`src/process.rs:914-937`), which ignores `raw_os_error`. The sole reader is an inline unit test at `src/process.rs:1016`.

## Fix Approach

- Remove `raw_os_error` from `RunResult` in `src/process.rs` and remove the dead `raw` plumbing in `src/cli/workflow/hooks.rs:90, 154, 164, 174` (retaining `ENOEXEC` handling on `cmd.spawn()` at line 71).
- Update the inline unit test at `src/process.rs:1016` to assert the `ENOEXEC` failure via `res.err` (e.g., matching `io::Error::from_raw_os_error(libc::ENOEXEC).to_string()`).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
