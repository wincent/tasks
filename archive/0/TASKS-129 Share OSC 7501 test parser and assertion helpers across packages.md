# TASKS-129: Share OSC 7501 test parser and assertion helpers across packages

Status: merged

## Description

Commit `301482e` moved `ProgramStatus` into `internal/terminal` and duplicated the OSC 7501 test helpers (`tmuxOSC7501Pattern`, `osc7501IDPattern`, `osc7501Record`, `parseTmuxOSC7501`, and `assertOSC7501States`) verbatim between `internal/terminal/program_status_test.go` and `internal/cli/program_status_test.go`. If the OSC 7501 wire format changes, both copies must be updated in lockstep.

## Requirements

- Extract shared OSC 7501 test parsing and assertion helpers into `internal/testutil` (consistent with `docs/adrs/0011-test-suite-architecture-and-isolation.md`), or decide to keep `internal/testutil` protocol-agnostic and document the rationale if closing without changes.
- Update `internal/terminal/program_status_test.go`, `internal/cli/program_status_test.go`, and `internal/cli/command_run_test.go` to use the shared helpers and remove the duplicate definitions.

## Verification

- Run `go test -race ./internal/testutil ./internal/terminal ./internal/cli`, `bin/vet`, and `bin/check-format`.
