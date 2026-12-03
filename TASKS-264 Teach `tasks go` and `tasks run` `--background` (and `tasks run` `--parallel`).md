# TASKS-264: Teach `tasks go` and `tasks run` `--background` (and `tasks run` `--parallel`)

Status: active

## Description

Allow `tasks go` and `tasks run` to detach from the controlling terminal and proceed in the background, and allow `tasks run` to launch multiple tasks in parallel in the background. Users can then monitor progress with `tasks status`, `tasks status --watch`, or `tasks tail`.

This is an alternative to running `tasks run N &` (which backgrounds the process, but still surfaces output and terminal status sequences in the controlling terminal and remains tied to the shell job/session).

### Flags and CLI matrix

Add `--background` (long-only) to `tasks go` and `tasks run`, and `--parallel` (long-only) to `tasks run`. Do not add either flag to `tasks pi` (which requires an interactive terminal).

- `tasks run N1 N2 N3`: run tasks serially in foreground.
- `tasks run --background N1 N2 N3`: run tasks serially in a single detached background worker.
- `tasks run --background --parallel N1 N2 N3`: run tasks in parallel across N detached background workers (one per task).
- `tasks run --background --parallel N1`: run the single task in the background (no warning).
- `tasks run --parallel N1 N2 N3`: usage error (exit 2): `--parallel cannot be used without --background`.
- `tasks run --parallel N1`: print a warning to stderr (`warning: --parallel cannot be used without --background; allowing this invocation because it targets a single task.`) and run `N1` in foreground.
- `tasks go --background 'title1'`: create the task synchronously in foreground, then run it in a detached background worker.
- `tasks go --parallel 'title1'`: usage error (exit 2): `` --parallel cannot be used with `tasks go` ``.
- Allow `--no-merge` with multiple task numbers when `--parallel` is set (since parallel tasks are independent); keep `--no-merge` disallowed for serial multi-task runs and `--worktree` disallowed for all multi-task runs.

### Detachment and startup handoff

- Re-exec `os.Executable()` (never `fork()` in Go/cgo) with `Setsid: true`, `Stdin: /dev/null`, preserved `Dir: cwd` and environment (`streams.environ()`), and value flags forwarded in `--flag=value` syntax (resolving relative `--worktree` paths) so dash-prefixed values are not misparsed by `looksLikeOption`.
- Use a readiness pipe handshake (passing a pipe write-end via `ExtraFiles` to an internal detached mode/hidden subcommand) so the foreground process waits until the child holds task/run locks, has prepared the worktree and session, has marked the task `active`, and has written `claim-N.json` before returning.
- On startup failure before handoff, write the error to the foreground stderr and exit with the corresponding exit code. If the foreground process is interrupted during the handshake, send `SIGTERM` to the child before exiting so no orphan is left behind.
- On handoff success, print the launched task details (Task, Topic, Checkout, Session, Log path, and PID) and exit 0, ensuring immediate `tasks status`, `tasks status --watch`, or `tasks tail` calls observe the active run without races.
- For `tasks run --background --parallel N1 N2 ...`, pre-validate upfront in the foreground (all task numbers exist and are readable, `pi` is on `PATH`, options are valid) before spawning any workers so typos fail fast without launching a partial set. Once spawning, launch all N workers concurrently and wait for all N readiness handshakes; if a subset fails startup (e.g. `ErrBusy`), leave healthy workers running, report both the launched tasks and per-task errors, and exit non-zero.
- Detached stdout is not a TTY, so `terminal.ProgramStatus` (OSC 7501) stays disabled automatically.

### Background logging

- Redirect detached stderr (capturing Pi startup/sandbox crashes, Git hook output, signing diagnostics, post-merge/cleanup warnings, and multi-task queue errors) to `<CommonDir>/tasks/run-<N>.log`, truncated per run and opened `0600` with `O_NOFOLLOW` and regular-file verification (per ADR-0008).
- Print the log path at launch. For serial multi-task background runs, start with `run-<N1>.log` and switch per-task stderr to `run-<Ni>.log` as the worker advances to subsequent tasks.

### PID visibility in `tasks status`

- Record `PID` (`os.Getpid()`) in `claim-N.json` (`taskSession`) in `startRun` and clear it in `finishRun` (for both foreground and background runs).
- Surface the PID in `tasks status`, `tasks status --watch` (e.g. inline `active (pid 12345)` / `active (12s, pid 12345)`), and `tasks status --json` (`"pid"`, `omitempty`), gated strictly on `live == true` (`run-N.lock` held) so stale or OS-recycled PIDs are never shown after a crash. This makes stopping a background run with `kill <pid>` straightforward without adding a new `tasks stop` command.

### Testing

- Follow ADR-0011: inject the detached launcher via `cli.IO` for fast, parallel unit tests in `internal/cli` (flag matrix, warnings/errors, `--no-merge` with `--parallel`, synchronous `tasks go` creation before detach, flag forwarding, PID/status rendering, and partial parallel startup failure).
- Add end-to-end executable tests in `cmd/tasks` verifying real detachment (`Setsid`), survival across parent exit / PTY close / `SIGHUP`, zero output leaked onto the parent PTY, `run-<N>.log` creation/permissions, and immediate `tasks status` / `tasks tail` visibility.
