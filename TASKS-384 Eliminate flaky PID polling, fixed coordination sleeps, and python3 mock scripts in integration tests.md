# TASKS-384: Eliminate flaky PID polling, fixed coordination sleeps, and python3 mock scripts in integration tests

Status: active

## Description

Split from `TASKS-361` (#3, #8) (Test suite audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`). Schedule after `tests/fixtures/mod.rs` is introduced.

## References

- `tests/launch_lifecycle_parity.rs:391-395,431-443,449,523-532`
- `tests/parallel_parity.rs:856,904-925,1038,1060-1071`
- `tests/pi_launcher_workflows.rs:797,833`
- `tests/cli_parity.rs:2248-2254` (`run_in_pty`)
- `tests/presentation_parity.rs:697`, `tests/merge_parity.rs:866` (mock `pi` scripts using `python3 -c`)

## Problem

1. `launch_lifecycle_parity.rs` and `parallel_parity.rs` write PID files with non-atomic `echo $$ > file`, poll `pid_file.exists()`, and immediately `.parse().unwrap()` (or drop unparsed PIDs from `PidGuard`), creating a load-sensitive TOCTOU flake (reproduced under parallel load) and risking leaked `sleep 30` helpers.
2. Fixed wall-clock coordination sleeps (`parallel_parity.rs:912` 350ms, `pi_launcher_workflows.rs:797,833` 2x250ms, `launch_lifecycle_parity.rs:449,532` 2x100ms, `cli_parity.rs:2251` 80ms) violate ADR-0011 and add latency/brittleness.
3. Mock `pi` scripts in `tests/presentation_parity.rs:697` and `tests/merge_parity.rs:866` invoke `python3 -c` for one-line JSON/text manipulation where sibling tests use POSIX `sed`, adding an implicit `python3` prerequisite to `bin/test`.

## Fix Approach

- Use the shared `read_pid_file` polling helper (and/or atomic temp-file + `mv` in mock scripts) everywhere PIDs are harvested, and always register them in `ProcessGroupGuard`/`PidGuard`.
- Replace `tests/parallel_parity.rs:912`'s 350ms sleep by waiting for `WATCH_ENTER` from the PTY reader thread (channel/atomic flag), remove the redundant 100ms sleeps in `tests/launch_lifecycle_parity.rs:449,532`, replace fixed waits in `tests/pi_launcher_workflows.rs:797,833` with barrier/lock-readiness checks, and synchronize `run_in_pty` (`tests/cli_parity.rs:2248-2254`) without relying on an 80ms guess.
- Replace `python3 -c` in `tests/presentation_parity.rs:697` and `tests/merge_parity.rs:866` with POSIX `sed`/`awk` matching sibling mock `pi` scripts.

## Verification

- Run affected test binaries repeatedly (including under parallel load) and verify no orphaned `sleep` processes remain.
- `bin/test`
- `bin/vet`
- `bin/check-format`
