# TASKS-350: Fix ENOTDIR lock-probe swallowing, start_detached_worker error cleanup, unchecked set_nonblocking/dup2 EINTR, and dead code

Status: active
Topic: rust

## Description

Follow-up state-probing, FD/pipe error-handling, and dead-code cleanup identified in the post-wave re-audit (`850cf4c` / verified still present on `fe583e2`). Complements merged `TASKS-343` and `TASKS-345` without overlapping active `TASKS-346` (`deny(unsafe_code)`) or open `TASKS-347` (ADR-0014 update). Wait for `TASKS-346` to merge before running this task so all `deny(unsafe_code)` bounds stay intact.

## Scope & Required Changes

- **Fail closed on `ENOTDIR` in lock probing (follow-up to `TASKS-321`/`TASKS-333`, `src/state.rs:263, 405`)**: Remove `|| err.raw_os_error() == Some(libc::ENOTDIR)` from `probe_lock_mode` and `LockProbeCache::held` so that when `<common_dir>/tasks` is a regular file (even with 0 unarchived tasks), `tasks status`, `tasks status --json`, and `tasks status --watch` fail closed with `not a directory` (exit 1) matching Go (`internal/state/probe.go:63-67, 196-200`).
- **Prevent deadlock on `start_detached_worker` error paths (follow-up to `TASKS-332`/`TASKS-345`, `src/cli/workflow.rs:2489, 2547`)**: On non-`EINTR` `sys::poll_readable` failure (line 2489) and on `MAX_READY_BYTES` exceeded in the `signals = None` branch (line 2547), drop `read_pipe` and call `terminate_startup_child(&mut child)` before waiting/returning `Err` so the parent never deadlocks waiting on a worker blocked writing to the readiness pipe.
- **Check `sys::set_nonblocking` return values (follow-up to `TASKS-345`)**: Propagate `sys::set_nonblocking(...)` errors instead of discarding them with `let _ =` at `src/process.rs:750`, `src/cli/workflow.rs:2476`, `src/safe_fs.rs:127`, and `src/safe_fs.rs:165`.
- **Retry `libc::dup2` on `EINTR` (`src/sys/process.rs:137, 366`)**: Wrap `libc::dup2` calls in `src/sys/process.rs` (`pre_exec` stdout-to-stderr redirection and `redirect_stderr_to`) in an `EINTR` retry loop per POSIX.
- **Remove leftover dead code (`src/cli/workflow.rs:2719, 7583`, `src/state.rs:562`, `src/store/mod.rs:3512`, `src/inspect.rs:1275`, `src/history.rs:690`)**: Delete unreferenced `pub fn launch_background_run` (superseded by `launch_detached_background`/`start_detached_worker`) and the obsolete `#[allow(dead_code)] fn _keep_*` shims.

## Verification

- Run `bin/check-format`, `bin/vet`, and `bin/test`.
- Add tests verifying `status` / `status --json` fail closed (exit 1, `not a directory`) when `<common_dir>/tasks` is a regular file with 0 tasks, and that `start_detached_worker` cleanly terminates a worker emitting >64 KiB on `--ready-fd` without deadlocking.
