# TASKS-302: Consolidate duplicated fixture, PTY, and FIFO test helpers in cmd/tasks

Status: merged

## Description

Consolidate repeated test fixture, PTY subprocess launcher, and FIFO gate boilerplate across `cmd/tasks/*_test.go`, identified in the test-suite audit (`TASKS-286`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`.

## Problem

Across `cmd/tasks/*_test.go`, four blocks of plumbing are copy-pasted repeatedly (~180 lines total):

- `.git/info/exclude` setup is duplicated 8 times after `seedRepo(t)` (`cmd/tasks/main_test.go:125`, `cmd/tasks/background_test.go:131, 382, 438, 528, 568`, `cmd/tasks/parallel_test.go:103, 283`).
- Self-reexec `pi` symlink directory setup is duplicated 7 times (`cmd/tasks/main_test.go:137`, `cmd/tasks/background_test.go:154, 451, 536, 593`, `cmd/tasks/parallel_test.go:129, 298`).
- The ~30-line PTY-attached subprocess launcher (`OpenPTYWithWidth`, `syncBuffer`, `master.Read` drain goroutine, `Setsid`/`Setctty`/`Ctty: 0`, `slave.Close()`, deferred cleanup) is duplicated 4 times (`cmd/tasks/background_test.go:163-192`, `cmd/tasks/parallel_test.go:146-195, 315-363`, `cmd/tasks/status_watch_test.go:42-86`).
- The signal-aware FIFO gate wait helper is duplicated 3 times (`cmd/tasks/main_test.go:46-60`, `cmd/tasks/background_test.go:49-65`, `cmd/tasks/parallel_test.go:49-64`).

## Fix Approach

- Consolidate these into small, focused package-local helpers in `cmd/tasks/local_fixture_test.go` (writing `.git/info/exclude` inside `seedRepo` where appropriate, plus `piToolDir(t)`, `startPTYCommand(...)`, and `waitGateOrSignal(path)`), preserving `t.Helper()`, ForkLock-safe PTY handling, signal cleanup, and identical test coverage across `cmd/tasks/main_test.go`, `cmd/tasks/background_test.go`, `cmd/tasks/parallel_test.go`, and `cmd/tasks/status_watch_test.go`.

## Verification

- `go test -count=2 ./cmd/tasks`
- `bin/test`, `bin/vet`, `bin/check-format`
