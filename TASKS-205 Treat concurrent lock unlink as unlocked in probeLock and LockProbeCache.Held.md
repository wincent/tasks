# TASKS-205: Treat concurrent lock unlink as unlocked in probeLock and LockProbeCache.Held

Status: blocked

## Description

In `internal/state/probe.go`, both `probeLock` (`probe.go:74-80`) and the cache-miss path of `(*LockProbeCache).Held` (`probe.go:186-189`) treat `os.ErrNotExist` on `os.OpenFile` as unlocked, and `LockProbeCache.Held`'s cache-hit path (`probe.go:146-149`) explicitly treats `errors.Is(lstatErr, os.ErrNotExist)` after `os.Lstat` as unlocked.

However, if a lock file is unlinked in the window between `os.OpenFile` and `os.Lstat` in `probeLock` or the cache-miss branch of `LockProbeCache.Held`, `os.ErrNotExist` is returned as a hard error instead of `(&Probe{}, nil)` / `(false, nil)`. In `tasks status --watch` (`internal/cli/status_watch.go:315,336`), this surfaces a spurious error banner in the TUI.

## Fix Approach

- In `probeLock` (`internal/state/probe.go:74-80`), if `os.Lstat` fails with `errors.Is(err, os.ErrNotExist)`, release any acquired lock/close the file descriptor cleanly and return `&Probe{}, nil`.
- In the cache-miss path of `(*LockProbeCache).Held` (`internal/state/probe.go:186-189`), if `os.Lstat` fails with `errors.Is(lstatErr, os.ErrNotExist)`, unlock (if `!held`), close the descriptor, ensure no stale cache entry remains, and return `false, nil`.
- Add unit tests in `internal/state/` covering lock-file removal between open and `Lstat` (or verifying consistent `ErrNotExist` handling).

## Verification

- Run `go test -race ./internal/state ./internal/cli -run 'Test.*Probe|Test.*Watch'`.
- Run `bin/vet` and `bin/check-format`.
