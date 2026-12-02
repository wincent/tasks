# TASKS-187: Trim redundant full-workflow PTY subtests in program_status_test.go

Status: merged

## Description

Split from TASKS-170 (Test suite quality audit round 2 of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d`, Finding 3).

### Problem

`internal/cli/program_status_test.go` consumes `8.17-9.31` CPU-seconds (~11-12% of all CPU time in `internal/cli`) across 17 full `taskWorkflowFixture` + `CapturePTY` + `Run(...)` subtests, even though production integration in `internal/cli/launch.go:84-98,173,248` and `internal/cli/command_go.go:64` is a thin wrapper around `terminal.NewProgramStatus`, `status.Working()`, and `status.Finish(ctx, err)`. Several subtests duplicate cheaper unit tests or sibling integration subtests:

- `TestProgramStatusLaunchWiring/env_enable_still_respects_outside_tmux_gating` (`program_status_test.go:295-301`, 0.52s) duplicates `TestResolveLaunchOptionsTerminalStatusPrecedence` (`internal/cli/config_test.go:225-397`) + `TestNewProgramStatusGating/disabled_without_TMUX` (`internal/terminal/program_status_test.go:127-134`).
- `TestProgramStatusLaunchWiring/no_color_still_emits_program_status` (`program_status_test.go:302-308`, 0.53s) tests `NO_COLOR=1`, which neither `launchTaskWithOptions` nor `NewProgramStatus` inspects.
- `TestProgramStatusFailuresEmitError` (`program_status_test.go:65-194`) runs four post-`Working()` error paths (`pi exit non-zero`, `pi needs attention`, `merge conflict`, `go failure emits error`) that all return into the same `status.Finish(ctx, err)` call.
- `TestProgramStatusRunAndGoSuccess` (`program_status_test.go:25-28`) runs three `run` success outcomes (`run merged`, `run no-merge`, `run closed without changes`) that all return `nil` into the same `status.Finish(ctx, nil)`.

### Fix Approach

- Keep distinct end-to-end coverage in `internal/cli/program_status_test.go`: `run merged`, `go merged`, `post-checkout hook failure` (verifying `status.Working()` before checkout hook), `pi exit non-zero`, `resumed checkout emits working and done with distinct id`, `TestProgramStatusCancellationClearsRecord`, `TestProgramStatusLaunchWiring` (`run disabled via config`, `go disabled via env`, `tasks pi does not emit`), `TestProgramStatusReadOnlyAndPreflight`, and `TestRunMultipleTasksProgramStatus`.
- Remove the redundant subtests (`run no-merge`, `run closed without changes`, `pi needs attention`, `merge conflict`, `go failure emits error`, `env enable still respects outside tmux gating`, and `no color still emits program status`), saving ~3.5-4.0 CPU-seconds in `internal/cli` with no loss of distinct risk coverage.

### Verification

- `go test -race -v -count=1 ./internal/cli -run 'TestProgramStatus|TestRunMultipleTasksProgramStatus'`
- `go test -race ./internal/terminal`
