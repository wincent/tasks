# TASKS-465: Bound tail header and info/exclude reads, drop unreachable TooLarge arms, and narrow test-only/redundant store exports

Status: merged

## Description

Source: `TASKS-454` (Security Finding 5) and `TASKS-457` (Dead Code Findings 4 and 6 partial).

## Problem

1. `src/tail.rs` (`open_validated_tail_session` at line 92, `ActivityTracker::poll_at` at line 161, `tail_session_file` at lines 942 and 1007) uses unbounded `read_until(b'\n', ...)` unlike `src/cli/workflow/sessions.rs:564` (`MAX_SESSION_HEADER_BYTES`, 64 KiB) and `src/cli/workflow/launch.rs:58` (1 MiB streaming line cap).
2. `src/store/bootstrap.rs:540` (`ensure_tasks_excluded`) reads `<common_dir>/info/exclude` via unbounded `open_regular_file` + `read_to_end`, leaving its `SafeFsError::TooLarge` match arm at line 554 unreachable; `src/store/scan.rs:314` and `src/store/topics.rs:267` also have unreachable `SafeFsError::TooLarge` arms on `open_regular_file`.
3. `ActivityTracker::poll` (`src/tail.rs:132-141`) is `pub` with zero production or integration-test callers (only called by inline unit tests in `src/tail.rs`), and `pub mod history;` in `src/store/mod.rs:6` is redundant with `pub use history::*;` (line 18).

## Fix Approach

- Cap session header reads in `src/tail.rs` to `MAX_SESSION_HEADER_BYTES` (64 KiB, matching `sessions.rs:564`) and apply a bounded line cap on subsequent `read_until(b'\n', ...)` reads (handling oversized lines cleanly without unbounded memory growth).
- Switch `ensure_tasks_excluded` (`src/store/bootstrap.rs:540`) to `read_bounded_regular_file(&exclude, true, MAX_CONFIG_BYTES)` so its `TooLarge` handling is live.
- In `src/store/scan.rs:314` and `src/store/topics.rs:267`, remove the unreachable `SafeFsError::TooLarge` arms (or switch to bounded reads if appropriate for ticket files; match the repo's existing ticket-read size posture).
- Narrow `ActivityTracker::poll` (`src/tail.rs:132`) to `#[cfg(test)] fn poll` and narrow `pub mod history;` (`src/store/mod.rs:6`) to `mod history;` (keeping `pub use history::*;` and keeping `TaskUpdate.commit` intact).
- Add unit tests for oversized session header / `info/exclude` handling.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
