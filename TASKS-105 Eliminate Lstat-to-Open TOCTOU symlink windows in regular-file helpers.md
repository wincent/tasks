# TASKS-105: Eliminate Lstat-to-Open TOCTOU symlink windows in regular-file helpers

Status: active

## Description

Split from TASKS-83.

Six regular-file helpers check `os.Lstat` + `info.Mode().IsRegular()` and then perform a separate `os.ReadFile` or `os.OpenFile` without `syscall.O_NOFOLLOW|syscall.O_NONBLOCK`:
- `regularContents` (`internal/store/commit.go:54-68`)
- `saveArtifacts` (`internal/cli/command_artifacts.go:122-130`)
- `readBranchReservation` (`internal/cli/cleanup_branches.go:118-126`)
- `ignoreCheckoutAt` (`internal/store/bootstrap.go:71-86`)
- `readSparsePolicy` (`internal/git/sparse.go:93-103`)
- `validateWorktreeContentWithValidation` (`internal/git/operation_safety.go:265-277`)

A concurrent local process (including an agent subprocess running in a worktree) can swap a checked path for a symlink or FIFO between `Lstat` and `Open`, allowing unintended file reads, appending `/tasks/` to a symlink target in `ignoreCheckoutAt`, or blocking on a FIFO.

## Steps

1. Consolidate regular-file reads onto a shared helper (or per-package pattern matching `openRegular` in `internal/cli/task_session.go:79` and `validateIndexFormat` in `internal/git/index_format.go:18`) that opens once with `os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK` and checks `f.Stat().Mode().IsRegular()` before reading.
2. Add `syscall.O_NOFOLLOW` to `os.OpenFile` in `ignoreCheckoutAt` (`internal/store/bootstrap.go:71-86`) and verify `f.Stat().Mode().IsRegular()` on the opened descriptor before writing.
3. Update all six call sites to use the single-open pattern (preserving existing error messages and symlink/special-file rejection behavior).
4. Add or verify tests confirming symlinks and FIFOs are rejected cleanly without blocking or following links.
5. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
