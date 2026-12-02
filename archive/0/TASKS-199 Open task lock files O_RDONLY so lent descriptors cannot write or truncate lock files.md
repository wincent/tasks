# TASKS-199: Open task lock files O_RDONLY so lent descriptors cannot write or truncate lock files

Status: merged

## Description

`openLock` (`internal/state/lock.go:26-40`) opens `.git/tasks/*.lock` files with `os.O_CREATE|os.O_RDWR|syscall.O_NOFOLLOW|syscall.O_NONBLOCK`, and `Lock.Lend()` (`internal/state/lock.go:108-124`) duplicates that file description into `ExtraFiles` for spawned `pi` (`internal/cli/launch.go:210-223`) and `tasks sh` (`internal/cli/command_sh.go:75-85`) child processes.

Even when a child runs under a path-based sandbox denying writes to `.git/tasks/`, an inherited `O_RDWR` descriptor allows writing to or truncating the lock file. On both supported platforms (`darwin` and `linux`), `flock(2)` supports `LOCK_EX` and `LOCK_SH` on `O_RDONLY` file descriptors.

## Fix Approach

- Change `openLock` in `internal/state/lock.go:27` from `os.O_RDWR` to `os.O_RDONLY` (`os.O_CREATE|os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK`, mode `0600`).
- Verify `TryLock`, `TrySharedLock`, `Acquire`, `Lend`, and `Probe` continue to work identically across concurrent exclusive/shared lock tests.
- Add a unit test in `internal/state/state_test.go` asserting that writing to a `Lock.Lend()` descriptor fails with `EBADF` while the flock remains held.

## Verification

- Run `go test -race ./internal/state ./internal/cli -run 'Test.*Lock|Test.*Sh|Test.*Launch'`.
- Run `bin/vet` and `bin/check-format`.
