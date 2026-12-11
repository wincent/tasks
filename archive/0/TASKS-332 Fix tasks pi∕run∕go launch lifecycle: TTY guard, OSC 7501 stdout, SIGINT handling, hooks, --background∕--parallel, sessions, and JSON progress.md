# TASKS-332: Fix tasks pi/run/go launch lifecycle: TTY guard, OSC 7501 stdout, SIGINT handling, hooks, --background/--parallel, sessions, and JSON progress

Status: merged
Topic: rust

## Description

Fix all launch, terminal, signal, session, background/parallel worker, and JSON progress regressions in `tasks pi`, `tasks run`, and `tasks go` (`src/cli/mod.rs`, `src/cli/workflow.rs`) compared to Go (`main` @ `6a04a0e`).

## Scope & Required Changes

- **`tasks pi` guards & preflight order (`src/cli/mod.rs:1438-1530`, `src/cli/workflow.rs:4066-4110`)**:
  - Enforce interactive terminal check at the start of `cmd_pi_or_run`: when `interactive && (!ctx.stdin_is_tty || !ctx.stdout_is_tty)`, fail immediately without mutating state with `` `tasks pi` requires a terminal; use `tasks run` for headless work ``.
  - Reject archived tasks (`{id} is archived; run 'tasks unarchive {id}' first`) in `tasks pi` and `tasks run`.
  - Read and validate the task BEFORE checking `pi` on PATH.
  - Validate `tasks/` worktree cleanliness on the ticket path even when `task.status == "active"`.
- **OSC 7501 parity (`src/cli/mod.rs:169-172, 1485-1530, 1640-1659`)**:
  - Drive `ProgramStatus` from `ctx.stdout_is_tty` and write OSC 7501 sequences to `ctx.stdout` (never `ctx.stderr`), matching Go `internal/cli/launch.go:100-118` and `docs/usage/configuration.md:27`.
  - Call `prog_status.working(...)` only AFTER preflight checks pass (task lookup, `pi` on PATH, checkout validation), and pass `interrupted = true` on signal cancellation so `state=clear` is emitted.
- **Foreground `SIGINT`/`SIGTERM` & exit-code propagation (`src/cli/workflow.rs:4201-4300`)**:
  - Install `SIGINT`/`SIGTERM` handling around foreground `pi` execution: signal `-child_pid` (with grace period + `SIGKILL`), mark the task `blocked`, finish session metadata, emit OSC 7501 `clear`, and exit cleanly/re-raise without orphaning `pi`.
  - Propagate `pi`'s non-zero exit code (and signal death `128 + sig`) through `WorkflowError` -> `CommandError::Exit` instead of flattening to 1, including in `--parallel`.
  - Align failure-reason precedence with Go (`internal/cli/launch.go:286-298`): check `code != 0` (`Pi exited with status <code>`) BEFORE `progress.failure` and `needs_attn`.
- **`post-checkout` hook (`src/cli/workflow.rs:380, 4079-4084`)**:
  - Invoke `run_hook_if_present` for `post-checkout` with `<zero-oid> <base-oid> 1` whenever `ensure_task_worktree` creates a fresh checkout, recording `record_launch_blocked` if the hook fails.
- **Session persistence, validation, and lock lending (`src/cli/workflow.rs:3674-3829, 4775-4796`)**:
  - Persist and consult `checkout-<sha256(worktree\0branch)>.json` fallback alongside `claim-<N>.json` (matching Go `internal/cli/task_session.go:118-265`).
  - Make `open_validated_session` return `Result<Option<File>, String>`, returning `Ok(None)` ONLY on `NotFound` and propagating invalid-header and symlink (`not a regular file`) errors fail-closed.
  - Lend task/run lock FDs to `pi` (`StateLock::lend()`) so orphaned grandchildren continue holding locks until the process group exits.
- **`--background` & `--parallel` worker hardening (`src/cli/workflow.rs:1527-1620, 2245-2280`, `src/cli/mod.rs:1665-1695`)**:
  - Create and validate `state_dir` (`0700`, non-symlink) BEFORE opening `run-<N>.log` (fixing fresh-repo `ENOENT` on all `--background` runs).
  - Acquire the task lock BEFORE opening/truncating `run-<N>.log` (preventing active run log truncation on lock contention), and spawn `--parallel` workers via `__run-detached` with readiness-pipe handoff (matching Go `internal/cli/parallel.go:99`).
  - Pass value options to detached/parallel child workers using `=` syntax (`--prompt={p}`, `--model={m}`, `--worktree={abs}`) so leading-dash values never crash worker parsing; report early startup errors in `cmd_run_detached` over `ready_fd`.
  - Return `WorkflowError::Reported` after writing a background failure block to `run-<N>.log` so `run_cli` does not print `tasks: ...` a second time.
- **JSON progress streaming & truncation (`src/cli/workflow.rs:3853-3990, 4240-4320`)**:
  - Apply Go's 1200-rune `shortResult` truncation (`\n(See the session for the rest.)`) to `session.summary`, `session.reason`, and no-change close notes.
  - Cap JSON progress line reads at 1 MiB (`piProgressMaxLine`).
  - Check `needs_attn` consistently against the same text used for stdout highlighting, align missing `toolName` text (`Running ...` / ` reported an error`), and route detached worker stdout to `/dev/null` matching Go if needed.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add integration tests covering `pi` non-TTY refusal & archived rejection, OSC 7501 on stdout-only & post-preflight & clear on SIGINT, foreground SIGINT killing mock `pi` & marking `blocked`, exit code 17/42/SIGTERM propagation & precedence over `stopReason: "error"`, `post-checkout` hook execution & block on failure, `checkout-<hash>.json` resume & corrupt/symlink session failure, fresh-repo `--background`, active log preservation on lock contention, `--prompt=-leading-dash` in `--background` & `--parallel`, single-write background error log, and 1200-rune summary truncation + 1 MiB line cap.
