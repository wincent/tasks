# TASKS-157: Move program_status gating and config-precedence matrices from CLI end-to-end tests to unit tests

Status: active

## Description

Split from TASKS-135 (Test suite quality audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 6 `program_status_test.go`).

### Problem

`internal/cli/program_status_test.go:257-455` (`TestProgramStatusGatingConditions` and `TestProgramStatusConfigAndEnvPrecedence`) provisions 22 full Git repositories, worktrees, merges, and PTYs to test gating and boolean config precedence that belong in fast unit tests:

- Four gating subtests (`outside tmux`, `empty tmux`, `non-terminal stdout`, `dumb terminal`) duplicate `internal/terminal/program_status_test.go:79-115` (`TestNewProgramStatusGating`).
- `preflight error` (`run 999`) and `non-launch command` (`list`) each build a fresh repo and create a task unnecessarily.
- All 4 `TestProgramStatusConfigAndEnvPrecedence` subtests run full `run`/`go` commits and merges solely to verify pure boolean precedence in `resolveLaunchOptions` (`internal/cli/config.go:27-44`).

### Fix Approach

- Keep concise CLI integration wiring tests in `internal/cli/program_status_test.go` verifying end-to-end OSC 7501 emission on launch, suppression when disabled, and suppression on read-only/preflight-error commands (sharing one fixture repo for read-only `run 999` and `list` checks).
- Move the full boolean config/env precedence matrix into unit tests of `resolveLaunchOptions` in `internal/cli/config_test.go` (alongside `TestResolveLaunchOptionsTerminalStatusError`), and ensure any gating edge cases not already in `internal/terminal/program_status_test.go` (`TestNewProgramStatusGating`) are covered there.

### Verification

- `go test -race ./internal/terminal ./internal/cli -run 'Test.*ProgramStatus|TestResolveLaunchOptions'`
