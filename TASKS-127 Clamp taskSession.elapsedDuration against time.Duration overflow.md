# TASKS-127: Clamp taskSession.elapsedDuration against time.Duration overflow

Status: active

## Description

## Description

In `internal/cli/task_session.go`, `taskSession.elapsedDuration()` multiplies `*r.ElapsedMS` by `time.Millisecond` without bounds checking:

```go
func (r *taskSession) elapsedDuration() time.Duration {
    if r == nil || r.ElapsedMS == nil || *r.ElapsedMS <= 0 {
        return 0
    }
    return time.Duration(*r.ElapsedMS) * time.Millisecond
}
```

If `claim-<n>.json` or `checkout-<hash>.json` contains a corrupted or hand-edited `elapsed_ms` value larger than `math.MaxInt64 / int64(time.Millisecond)`, the multiplication overflows `int64` and can wrap to a negative or arbitrary `time.Duration` (which `setElapsedDuration` would then clamp to `0` on the next run).

## Requirements

- Guard `taskSession.elapsedDuration()` (`internal/cli/task_session.go`) against `int64` overflow by clamping `*r.ElapsedMS` at `math.MaxInt64 / int64(time.Millisecond)` (returning the maximum representable millisecond `time.Duration`, or `math.MaxInt64`).
- Also ensure `finishRun` and `watchedTask.elapsedAt` (`internal/cli/status_watch.go`) do not wrap to negative durations when adding a positive `delta` to an already-clamped/saturated `elapsed` duration.

## Verification

- Add unit tests in `internal/cli/launch_test.go` and `internal/cli/command_status_watch_test.go` covering `math.MaxInt64` and boundary `elapsed_ms` values across `elapsedDuration`, `finishRun`, and `watchedTask.elapsedAt`.
- Run `go test -race ./internal/cli`, `bin/vet`, and `bin/check-format`.
