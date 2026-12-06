# TASKS-320: Fix tasks run --parallel pipe-EOF hang and match Go per-task log/summary output

Status: merged
Topic: rust

## Description

Fix two bugs in `launch_parallel_runs` (`src/cli/workflow.rs`) compared to Go `main` (`internal/cli/parallel.go`, `internal/cli/detached.go`):

1. **Eliminate hang when grandchild processes inherit stdout:** `launch_parallel_runs` currently sets `stdout = Stdio::piped()` and reads until EOF before calling `child.wait()`. When a detached grandchild (such as `nono-proxy` spawned by the `pi` launcher) inherits the pipe FD, EOF never arrives and `tasks run --parallel` hangs forever even after all worker processes have exited. Redirect each worker's stdout and stderr to a per-task log file (`run-<N>.log` under `<common_dir>/tasks-state/`) and wait directly on `child.wait()` (never blocking on pipe EOF).
2. **Silence interleaved `nono` stderr noise and match Go's clean summary:** Because `launch_parallel_runs` currently uses `stderr = Stdio::inherit()`, parallel workers interleave multiple full `nono` capability banners onto the terminal. Redirecting worker stdout/stderr to `run-<N>.log` eliminates that noise; instead:
   - Print a clean launch header / live scoped status view (matching Go's `launchParallelForeground` on an interactive terminal, or concise start/completion lines when non-interactive).
   - After all workers exit, inspect final task statuses and saved `claim-<N>.json` failure reasons and print a concise per-task summary (referencing `run-<N>.log` on failure).
   - Forward `SIGINT`/`SIGTERM` cleanly to worker process groups with a grace period before `SIGKILL`.

Verify with `bin/check-format`, `bin/vet`, and `bin/test`, including a regression test where a mock worker spawns a detached sleep grandchild holding stdout open and `launch_parallel_runs` still returns promptly once the worker exits.

## Merged (2026-12-06T21:36:04Z)

Merged into `rust` at `5792113f734fad7b8341ec112bb40ba36e4e7d17`.
