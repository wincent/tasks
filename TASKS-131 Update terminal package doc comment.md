# TASKS-131: Update terminal package doc comment

Status: active

## Description

After commit `301482e` moved `ProgramStatus` into `internal/terminal` (joining `Plain` in `internal/terminal/plain.go`), the package comment in `internal/terminal/terminal.go` still describes `package terminal` narrowly as the POSIX terminal adapter shared by command rendering and interactive editing.

## Requirements

- Update the package doc comment in `internal/terminal/terminal.go` so it reflects all package responsibilities: POSIX terminal detection/sizing/input, terminal control-sequence stripping (`Plain`), and OSC 7501 program status emission (`ProgramStatus`), while noting that it does not install signal handlers.

## Verification

- Run `bin/vet` and `bin/check-format`.
