# TASKS-114: Harden CapturePTY deadline handling and runStoreGit config isolation

Status: merged

## Description

Follow-up from the final review sweep of TASKS-85 through TASKS-107 (specifically TASKS-96 and TASKS-101).

Two minor test-helper robustness gaps remain:

- In `internal/testutil/pty.go` (`CapturePTY`, lines 72-93), the reader goroutine sets a fixed 10-second `master.SetReadDeadline(time.Now().Add(10 * time.Second))` and silently returns whatever bytes were buffered if `master.Read` returns any error (including `os.ErrDeadlineExceeded`). Under heavy parallel test load or `-race`, a test taking longer than 10 seconds before calling the drain callback can silently receive truncated PTY output rather than failing with a clear timeout diagnostic.
- In `internal/store/topics_test.go` (`runStoreGit`, lines 13-19), `git` is invoked without `-c core.hooksPath=/dev/null -c commit.gpgsign=false` (unlike `systemGit` in `internal/cli/git_fixture_test.go:22`), leaving it exposed to system `/etc/gitconfig` hook or commit-signing settings.

## Steps

1. In `internal/testutil/pty.go`, harden `CapturePTY` so read deadline expiry cannot silently truncate output: either avoid an arbitrary short wall-clock deadline (relying on `go test -timeout` and `t.Cleanup`'s `ClosePTY`) or capture and report `os.ErrDeadlineExceeded` (via `t.Errorf`/`t.Fatalf` when the drain callback runs) if the deadline ever triggers before the EOF sentinel.
2. In `internal/store/topics_test.go`, pass `-c core.hooksPath=/dev/null -c commit.gpgsign=false` in `runStoreGit` (matching `systemGit` in `internal/cli/git_fixture_test.go`).
3. Verify with `bin/test`, `go test -race ./...` (excluding sandbox-blocked tests if run in a sandbox), `bin/vet`, and `bin/check-format`.
