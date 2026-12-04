# TASKS-293: Initialize libgit2 in git.ConfigurationBool

Status: closed

## Description

Fix missing libgit2 initialization in `git.ConfigurationBool` identified in the correctness audit (`TASKS-285`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`.

## Problem

In `internal/git/config_entries.go:85-103`, `ConfigurationBool` calls `C.git_config_parse_bool` and `nativeError` (`C.git_error_last()`) directly without first calling `initialize()`, unlike sibling standalone exported helpers `ConfigurationPath` (`internal/git/config_entries.go:106-113`) and `ValidBranchName` (`internal/git/head.go:9-20`). A standalone caller invoked before any `git.Open` (such as `signing.ParsePolicy`) bypasses the libgit2 1.9.x ABI check and can lose native error details on invalid boolean values.

## Fix Approach

- Call `if err := initialize(); err != nil { return false, err }` at the start of `ConfigurationBool` in `internal/git/config_entries.go`, matching `ConfigurationPath`.
- Add or extend a unit test in `internal/git/config_environment_test.go` verifying `ConfigurationBool` parses valid values and returns an error on invalid values.

## Verification

- `go test -count=1 ./internal/git ./internal/adapters/signing`
- `bin/test`, `bin/vet`, `bin/check-format`

## Run result (2026-12-04T13:42:37Z)

No changes are needed. The fix and unit tests for TASKS-293 are already present on the current branch (`HEAD` at `6b33dff74926fc5383bf2fee3b74ec285cbb861a`), introduced by commit `cb3e461b311cf0375bbeaccf2d52df41a97896b6` (`fix(git): initialize libgit2 in ConfigurationBool`) and merged into `main` via `ccb04058eabb21ef911247a7c03ccf6379d9f0c9`:

- [`internal/git/config_entries.go:85-88`](file:///Users/greg.hurrell/code/tasks/.agent-worktrees/tasks-293-4170016767/internal/git/config_entries.go#85): `ConfigurationBool` calls `if err := initialize(); err != nil { return false, err }` before locking the OS thread and invoking `C.git_config_parse_bool`, matching `ConfigurationPath`.
- [`internal/git/config_environment_test.go:387-441`](file:///Users/greg.hurrell/code/tasks/.agent-worktrees/tasks-293-4170016767/internal/git/config_environment_test.go#387): `TestConfigurationBool` verifies valid boolean parsing (valueless, true/false/yes/no/on/off, numeric, uppercase, empty), invalid value error handling with native `*git.Error` detail, NUL-byte rejection, and standalone libgit2 initialization.

### Checks Run (at `6b33dff74926fc5383bf2fee3b74ec285cbb861a`)

- `go test -count=1 -run '^Tes
(See the session for the rest.)
