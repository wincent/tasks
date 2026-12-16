# TASKS-600: Add tasks stop command to gracefully stop active task runs

Status: merged

## Description

### Problem

`tasks` provides a complete lifecycle for background and parallel runs (`tasks run --background`, `tasks run --parallel`, `tasks status`, `tasks tail`, `tasks merge`, `tasks cleanup`), except for stopping an active run. Today, canceling a single task out of a parallel or background batch requires manually inspecting `tasks status` for a PID, invoking `kill` externally (with the risk of picking the wrong signal, hitting a recycled PID, or killing all sibling workers via Ctrl-C in `tasks run --parallel`), and polling `tasks status` until the worker finishes tearing down `pi` and releasing its locks.

### Desired behavior

- **CLI interface (`src/cli/args.rs`, `src/cli/mod.rs`, `src/cli/exec.rs`)**:
  - Add `tasks stop NUMBER [NUMBER ...] [--no-wait]` (accepting bare task numbers or `PREFIX-N` IDs via `resolve_task_numbers`, supporting multiple tasks in one invocation, and rejecting missing/unknown/duplicate-or-invalid arguments before signaling any process).
  - Register `stop` in `all_commands` with `mutating: true` (so typo autocorrect refuses to run it implicitly) and clear `--help` text matching existing CLI style (unquoted standalone flags, 2-space option alignment).
  - Enforce `require_worktree_or_project_root(&opened)` so running `tasks stop` from inside `.git/` fails closed with exit 1, matching `run`, `pi`, `go`, `merge`, and `cleanup`.
- **Safe, lock-verified signaling (`src/cli/workflow/stop.rs`, `src/sys/process.rs`)**:
  - For each target task, probe `<state_dir>/run-<N>.lock` (`probe_lock`) and read `<state_dir>/claim-<N>.json` (`read_task_session`).
  - If `run_lock` is not held: fail closed for that target with a clear diagnostic (distinguishing an idle task `"<ID> is not running"` from a task whose `task_lock` is held by another non-run operation such as `merge` or `edit`).
  - Validate the recorded `pid` (`pid > 1` and `pid != std::process::id()`), re-verify `probe_lock(&run_lock_path)` is still held immediately before signaling, and send `libc::SIGTERM` to `pid` (via a `src/sys/process.rs` helper that preserves `io::Result<()>` so `ESRCH` and `EPERM` can be distinguished).
  - **Never** signal `-pid` (`signal_process_group`) and **never** send `SIGKILL` directly to the `tasks` launcher: a foreground `tasks run` or interactive `tasks pi` may not be a process-group leader, and `tasks` itself already catches `SIGTERM`, forwards it to `pi`'s `setsid` process group, escalates to `SIGKILL` after its grace period, marks the task `blocked`, and releases `run_lock` and `task_lock`.
  - Handle the benign exit race cleanly: if signaling returns `ESRCH`, re-probe `run_lock`; if `run_lock` is now released, report the task as stopped; if `run_lock` is still held while the recorded leader PID is dead (`ESRCH`), report an actionable error naming the dead leader PID and held `run_lock` rather than hanging.
- **Waiting and multi-task behavior**:
  - When multiple tasks are specified (`tasks stop 1 2`), signal all active targets first and then wait for all of them concurrently (so teardowns overlap rather than serialize).
  - By default (without `--no-wait`), poll `probe_lock(&run_lock_path)` until every signaled task's `run_lock` is released (or a bounded wait timeout expires, returning a clear timeout error), honoring `SIGINT`/`SIGTERM` cleanly if the user interrupts `tasks stop` itself.
  - With `--no-wait`, return immediately after sending `SIGTERM` to all valid targets and print a concise confirmation per task.
  - Exit 0 when every requested task was stopped cleanly (or signaled cleanly under `--no-wait`); exit 1 when any target was not running, lacked a valid live PID, returned `EPERM`/error, or timed out waiting for lock release, printing per-task outcomes cleanly to stdout/stderr.
- **Strictly non-destructive**:
  - `tasks stop` must never delete or modify the task's worktree, branch, commits, or Pi session transcript; stopped tasks remain resumable via `tasks run <N>`.
- **Documentation**:
  - Add `tasks stop` to `README.md` / `docs/usage/getting-started.md` where the run/status/tail lifecycle commands are listed (single-line Markdown paragraphs/list items, ASCII quotes).

### Invariants

- Confine any new `libc::kill` error-preserving helper strictly inside `src/sys/process.rs` (zero new `unsafe` outside `src/sys/`, complying with ADR-0014).
- Never signal `pid <= 1`, `std::process::id()`, or a process group `-pid`.
- Keep all new functions concise and modular (complying with ADR-0015 and `clippy::too_many_lines`).

### Verification

- Add unit tests covering argument parsing, PID safety guards (`pid <= 1`, self PID, missing/invalid claim), and non-running / stale-leader error classification.
- Add integration tests (in `tests/integration/launch_lifecycle.rs` or a dedicated module under `tests/integration/`) verifying:
  - `tasks stop <N>` on a `tasks run --background` task sends `SIGTERM`, waits for `run_lock` and `task_lock` release, transitions the task to `blocked`, preserves the worktree/branch/session, and allows a subsequent `tasks run <N>` to resume and succeed.
  - Surgical cancellation during `tasks run --parallel 1 2`: running `tasks stop 2` stops only task 2 while task 1 finishes cleanly.
  - `tasks stop <N> --no-wait` returns promptly after signaling.
  - `tasks stop` on a non-running, archived, or missing task fails closed with clear diagnostics and exit 1.
  - `tasks stop` from inside `.git/` fails closed with exit 1.
- Run `bin/test`, `bin/vet`, `bin/check-format` (and `bin/check-policy` once landed).
