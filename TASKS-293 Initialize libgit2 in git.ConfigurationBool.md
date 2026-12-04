# TASKS-293: Initialize libgit2 in git.ConfigurationBool

Status: active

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
