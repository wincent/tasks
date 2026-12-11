# TASKS-280: Support foreground `tasks run --parallel` with a scoped watch view

Status: merged

## Description

Allow `tasks run --parallel` without `--background` to run multiple tasks concurrently while staying in the foreground, showing a scoped live watch view and emitting OSC 7501 terminal program status until all launched tasks finish.

This complements TASKS-279 (OSC 7501 in `tasks status --watch`) and builds on the parallel worker infrastructure introduced in `a773564` (TASKS-264).

### Flags and CLI matrix

Update `internal/cli/command_run.go` and `internal/cli/launch.go`:

- `tasks run N1 N2 N3 --parallel`: launch `N1`, `N2`, `N3` concurrently in parallel workers, stay in the foreground showing a scoped watch view (on an interactive terminal) until all launched workers exit, emit OSC 7501 (`working` -> `done`/`error`/`clear`), print a concise completion summary, and return exit code 0 if all succeeded or non-zero if any failed or blocked.
- `tasks run N1 N2 N3 --parallel --background`: keep existing detached behavior from TASKS-264 (print launched worker details and exit immediately, no OSC 7501).
- `tasks run N1 --parallel` (single task without `--background`): run `N1` normally in the foreground without the old warning (`--parallel` is now valid without `--background`).
- Keep `--no-merge` allowed with multiple task numbers when `--parallel` is set (both foreground and `--background`), and keep `--worktree` disallowed with multiple task numbers.
- Keep `tasks go --parallel` rejected and `tasks pi` unaffected.
- Update `tasks run --help` (and any relevant docs under `docs/`) to reflect that `--parallel` works both in the foreground and with `--background`.

### Worker execution and cancellation

- Pre-validate upfront in the foreground (`prevalidateParallelLaunch`) before spawning any workers so invalid task numbers, missing `pi`, or invalid options fail fast without launching a partial set.
- Spawn one worker process per task concurrently using the existing `__run-detached` re-exec and readiness pipe handshake (`Setsid: true`, `/dev/null` stdio, per-task `run-<N>.log` stderr) so concurrent workers never interleave on the foreground terminal.
- Unlike `--background` (which calls `cmd.Process.Release()`), retain worker process handles in the foreground parent so the parent waits directly for all launched workers to exit and captures each worker's exact exit status.
- **Partial startup failure:** If a subset of tasks fails startup before readiness handoff (e.g., `ErrBusy`) while others start cleanly, continue monitoring the healthy launched workers until they finish, include the startup failures in the final summary, emit OSC 7501 `error`, and exit non-zero. If all tasks fail startup, fail immediately without entering the watch view.
- **Foreground interruption (`Ctrl-C` / `SIGTERM`):** When the parent context is cancelled during startup or while monitoring, leave the alt-screen watch view cleanly, send `SIGTERM` to each still-running worker's process group (`-pid`, falling back to `SIGKILL` after a bounded grace period) and wait for workers to exit so no orphans are left behind, emit OSC 7501 `clear`, and exit with the cancellation error.

### Scoped watch view and non-TTY behavior

- **Interactive terminal (`terminal.IsTerminal(streams.In) && terminal.IsTerminal(streams.Out) && TERM != "dumb"`):** Reuse `watchStatus` (`internal/cli/status_watch.go`) in a scoped mode restricted to the launched task numbers (so unrelated tasks in the repo do not clutter the view). Keep the alt-screen view live with elapsed time, last activity, PID, and per-task status until all launched workers have exited, then leave alt-screen and print a concise final summary per task (ID, outcome/status, and log path when a task failed or needs attention).
- **Non-interactive / `TERM=dumb`:** Do not enter alt-screen or emit ANSI watch frames; launch all workers, wait for them to finish, and print the plain summary/errors to stdout/stderr.

### OSC 7501 program status

- Reuse the single flat ID `terminal.ProgramStatus` (`id=tasks/<32-hex>`, `app=tasks`) gated on `opts.terminalStatus` (`terminal.status` / `TASKS_TERMINAL_STATUS`), TTY stdout, nonempty `TMUX`, and `TERM != "dumb"`.
- Emit `working` once parallel launch begins and hold it until the entire batch finishes (do not transition to `done` while other tasks in the batch are still running).
- Finish with `done` if all tasks succeeded, `error` if any task failed startup, failed execution, or ended up `blocked`, or `clear` on cancellation/unexpected unwind.

### Testing

- Update existing unit tests in `internal/cli/background_test.go` (and `internal/cli/cli_test.go`) where `--parallel` without `--background` was previously rejected or warned.
- Add unit tests in `internal/cli` (using injected worker/launcher hooks per ADR-0011) covering:
  - foreground multi-task `--parallel` success, partial startup failure, per-worker failure/blocked exit codes, and `--no-merge`,
  - single-task foreground `--parallel` running cleanly without warning,
  - scoped watch rendering filtering out unrelated tasks and exiting automatically when all launched workers exit,
  - non-TTY / `TERM=dumb` fallback without alt-screen frames,
  - OSC 7501 state sequences (`working` -> `done`, `working` -> `error`, `working` -> `clear` on cancel, and gating via `TASKS_TERMINAL_STATUS=0`).
- Add end-to-end executable tests in `cmd/tasks` verifying real concurrent foreground workers, per-task `run-<N>.log` output, clean `Ctrl-C`/cancellation termination of child process groups with no orphans, and OSC 7501 emission on a PTY.
