# TASKS-513: Add shared mock-pi helper, unit-test launch progress parsing, and decompose launcher and presentation mega-tests

Status: merged

## Description

Split from `TASKS-492` (Findings 3 parts 1/5/6, 4 parts 1-2, 5 part 3 `launch_lifecycle`/`pi_launcher_workflows`, 8 mock-`pi` helper, and 9 `launch_lifecycle.rs` stale comments).

## Problem

1. `tests/integration/launch_lifecycle.rs:656` (`json_progress_truncation_1mib_line_cap_missing_toolname_and_needs_attention`, 2.81s) spawns 3 full `tasks run` subprocesses + worktrees + mock `pi` scripts to test pure parsing/formatting (`PiJsonProgress::push_bytes`, missing `toolName`, ANSI-stripped `needs_attention`, `short_result` 1200-rune truncation) because `src/cli/workflow/launch.rs` has no `#[cfg(test)]` unit tests.
2. `tests/integration/pi_launcher_workflows.rs:1309-1609` runs 6 full-subprocess `PI_CODING_AGENT_DIR` tests (up to 3.76s) where 5 perform unnecessary `git add` + `git commit` + merge work even though checking `PI_CODING_AGENT_DIR` and session path needs no commit/merge and unit tests in `src/cli/workflow/detached.rs:860` and `src/cli/workflow/parallel.rs:1095` already exhaustively test env forwarding/scrubbing.
3. Multi-topic mega-tests hurt per-test parallelism and failure localization: `tests/integration/pi_launcher_workflows.rs:273` (3.32s, 4 PTY launches) and `:1610` (4.31s, 3 launches); `tests/integration/presentation.rs:344` (2.95s), `:453` (2.57s, 3 PTY launches), and `:650` (2.94s); `tests/integration/launch_lifecycle.rs:30` (112L) and `:501` (151L, 2.38s).
4. `launch_lifecycle.rs:297` (`tasks_run_parallel_propagates_worker_exit_code`) belongs in `tests/integration/parallel.rs`, `launch_lifecycle.rs:750-1122` (372L) is a self-contained detached `--ready-fd` startup suite, and the same ~10-line mock-`pi` `--session`/`cwd` shell snippet is copy-pasted across 8 sites (`pi_launcher_workflows.rs`, `presentation.rs`, `tail.rs`). Lines `337,501,656` of `launch_lifecycle.rs` also retain stale numbering/Go-port comments.

## Fix Approach

- Add a small safe mock-`pi` script helper on `TestEnv` in `tests/fixtures/mod.rs` (preserving `#![deny(unsafe_code)]`) and replace the duplicated `--session`/`cwd` mock-`pi` snippets in `pi_launcher_workflows.rs`, `presentation.rs`, and `tail.rs`.
- Add direct unit tests in `src/cli/workflow/launch.rs` for `PiJsonProgress` and `short_result`, trimming `launch_lifecycle.rs:656` to a single lean end-to-end integration test.
- Drop unnecessary git commits/merges from the `PI_CODING_AGENT_DIR` mock `pi` in `pi_launcher_workflows.rs:1309-1609` and consolidate redundant `--background` variants (which all share `start_detached_worker_with_exe`).
- Move `launch_lifecycle.rs:297` to `tests/integration/parallel.rs`, extract `launch_lifecycle.rs:750-1122` into a cohesive `tests/integration/detached_ready_fd.rs` module (updating `tests/integration.rs`), optionally co-locate the 4 `BareContainerFixture` tests from `pi_launcher_workflows.rs:1132-1308` into `tests/integration/bare_worktrees_layout.rs`, decompose the listed mega-tests in `pi_launcher_workflows.rs`, `launch_lifecycle.rs`, and `presentation.rs` into single-behavior `#[test]` functions, and clean stale comment numbering/Go-port comments.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
