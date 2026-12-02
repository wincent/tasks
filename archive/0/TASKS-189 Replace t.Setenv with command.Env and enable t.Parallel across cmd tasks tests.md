# TASKS-189: Replace t.Setenv with command.Env and enable t.Parallel across cmd tasks tests

Status: merged

## Description

Split from TASKS-170 (Test suite quality audit round 2 of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d`, Finding 5).

### Problem

`cmd/tasks` currently has zero `t.Parallel()` calls (`0.99s` uncontended / `2.16s` loaded). `TestExecutableForwardsAndPreservesSignalsAfterChildCleanup` (`cmd/tasks/main_test.go:98-155`) accounts for `0.46s` uncontended (`1.23s` full-suite) across its two sequential subtests (`SIGINT` `0.23s`, `SIGTERM` `0.23s`) because lines 98-101 call `t.Setenv` four times (`TASK_TEST_MAIN_HELPER`, `TASK_TEST_MAIN_PID`, `TASK_TEST_MAIN_SIGNAL`, `PATH`) solely to configure `exec.CommandContext`, whereas every other test in `cmd/tasks` (`main_test.go:58`, `pipe_test.go:49`, `denial_test.go:29`) passes child env via `command.Env`.

### Fix Approach

- Replace the four `t.Setenv` calls in `TestExecutableForwardsAndPreservesSignalsAfterChildCleanup` (`cmd/tasks/main_test.go:98-101`) with `command.Env = testutil.EnvWithOverrides(...)` (or `append(os.Environ(), ...)` if `EnvWithOverrides` is not yet exported).
- Add `t.Parallel()` to all four top-level tests (`cmd/tasks/main_test.go:47`, `main_test.go:68`, `cmd/tasks/pipe_test.go:16`, `cmd/tasks/denial_test.go:12`) and to both `SIGINT`/`SIGTERM` subtests in `TestExecutableForwardsAndPreservesSignalsAfterChildCleanup`, ensuring all `defer` cleanups use `t.Cleanup` where needed for parallel subtests.

### Verification

- `go test -race -v -count=1 ./cmd/tasks -run 'TestExecutableVersionOutsideRepository|TestExecutableForwardsAndPreservesSignalsAfterChildCleanup|TestExecutableTailClosedPipeExitsNormally'`
- `go test -count=1 ./cmd/tasks` (outside nested sandbox for `TestNativeLifecycleWithOSExecutionDenied`)
