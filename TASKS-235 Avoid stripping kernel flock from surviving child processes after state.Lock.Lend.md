# TASKS-235: Avoid stripping kernel flock from surviving child processes after state.Lock.Lend

Status: active

## Description

From `TASKS-229` (finding #2, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

`state.Lock.Lend()` duplicates the lock file descriptor onto the same open-file description so child processes retain continuous `flock` protection even if the launcher exits or dies. `(*state.Lock).Release()` (`internal/state/lock.go:150-170`) explicitly issues `syscall.Flock(fd, syscall.LOCK_UN)` before closing, which drops the `flock` for all processes sharing that open-file description.

- In `runLaunchTask` (`internal/cli/launch.go:117,204,253`), `runLock.Release()` runs unconditionally right after `runner.Run(ctx, child)`, and `defer lock.Release()` / `defer runLock.Release()` run on every exit path. When `tasks run` fails `RequireGroupExit` because a spawned child is still alive in the process group (`internal/process/process.go:105-113`), when `tasks run` is cancelled while an asynchronous `SIGKILL` to a grandchild is still completing, or when interactive `tasks pi` (`Group: false`) exits while a backgrounded tool still holds the lent descriptors `loan` and `live`, calling `Release()` forcibly unlocks both `run-<N>.lock` and `<prefix>-<N>.lock` out from under the still-running processes.
- In `shellTask` (`internal/cli/command_sh.go:64,83`), `defer lease.Release()` runs unconditionally even though `tasks sh` sets `Group: false`, dropping `checkout-use-<prefix>-<N>.lock` out from under any surviving background child holding `loan`.

## Fix Approach

- In `internal/process/process.go`, export a sentinel error (e.g., `ErrGroupStillRunning`) returned when `RequireGroupExit` observes surviving group members.
- In `runLaunchTask` (`internal/cli/launch.go`), track whether `Lend()` descriptors were handed to `runner.Run` and only call `runLock.Release()` and `lock.Release()` when either no child was launched with lent descriptors or `RequireGroupExit` confirmed `ESRCH` for the process group (`!interactive && ctx.Err() == nil && !errors.Is(result.Err, process.ErrGroupStillRunning)`). On any other exit path after launch, call `Close()` instead of `Release()` so the kernel `flock` stays held until the last child closes its inherited descriptor.
- In `shellTask` (`internal/cli/command_sh.go`), call `lease.Release()` only on early returns before launch; once `runner.Run` starts a child with `loan`, call `lease.Close()` instead of `lease.Release()` so surviving background children retain the shared checkout lease.
- Add unit tests in `internal/process/process_test.go` and `internal/cli/` verifying that `ErrGroupStillRunning`, cancelled runs, and surviving background children under `tasks pi` / `tasks sh` keep the lock busy until the child exits, while normal `tasks run` completion still releases cleanly.

## Verification

- Run `go test -race -count=1 ./internal/process ./internal/state ./internal/cli -run 'Test.*Launch|Test.*Run|Test.*Pi|Test.*Sh|Test.*Lock|Test.*Group'`.
- Run `bin/vet` and `bin/check-format`.
