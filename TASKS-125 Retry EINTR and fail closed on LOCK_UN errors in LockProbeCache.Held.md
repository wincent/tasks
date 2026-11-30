# TASKS-125: Retry EINTR and fail closed on LOCK_UN errors in LockProbeCache.Held

Status: active

## Description

## Description

In `internal/state/probe.go`, `flockNonBlock` retries `syscall.Flock` on `syscall.EINTR`, but both `syscall.LOCK_UN` calls in `LockProbeCache.Held` ignore the return value without retrying:

```go
if !held {
    _ = syscall.Flock(int(entry.file.Fd()), syscall.LOCK_UN)
}
```

In the one-shot `Probe.Close()`, the descriptor is immediately closed after `LOCK_UN`, so the kernel releases any lock regardless. In `LockProbeCache.Held`, however, the descriptor remains open in `c.entries[path]` across watch ticks. If `LOCK_UN` fails (for example due to `EINTR`), `LockProbeCache` retains `LOCK_SH` on `merge.lock`, `run-N.lock`, or `task-N.lock` until a later poll or `Close()`, which can cause concurrent `TryLock(LOCK_EX)` calls in `tasks run` or `tasks merge` to spuriously fail and `Acquire` to stall.

## Requirements

- Extract an `unlockFlock(fd int) error` helper in `internal/state/probe.go` that retries `syscall.Flock(fd, syscall.LOCK_UN)` on `syscall.EINTR` (mirroring `flockNonBlock`).
- Use `unlockFlock` in `LockProbeCache.Held` (and in `probeLock` / `Probe.Close` for consistency).
- On the cached fast path and slow path in `LockProbeCache.Held`, if `unlockFlock` returns a non-nil error, fail closed by closing and removing/not caching the file descriptor so a descriptor with an unknown lock state is never retained in `c.entries`.

## Verification

- Add unit test coverage in `internal/state/state_test.go` for `unlockFlock` / `LockProbeCache.Held` unlock error handling (including confirming that an unlock failure evicts and closes the cached descriptor rather than retaining it).
- Run `go test -race ./internal/state`, `bin/vet`, and `bin/check-format`.
