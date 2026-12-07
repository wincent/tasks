# TASKS-336: Fix attach_direct_execve pointer smuggling and ManagedWorker::terminate reap-before-kill race

Status: blocked
Topic: rust

## Description

## Description

Audit of `unsafe` on `rust` (`ca93c1f`) identified two process-management soundness/correctness issues: pointer-to-`usize` smuggling in `src/process.rs` and a reap-before-kill race contradicting a `// SAFETY:` comment in `src/cli/workflow.rs`.

## Scope & Required Changes

- **Fix `attach_direct_execve` pointer smuggling (`src/process.rs`)**:
  - `attach_direct_execve` is a safe function that takes `&PreparedExec`, casts `exec_path`/`argv_ptrs`/`env_ptrs` to `usize`, and captures those integers in a `'static` `Command::pre_exec` closure. Dropping `PreparedExec` before `cmd.spawn()` would cause a use-after-free in the forked child, and the integer round-trip discards pointer provenance.
  - In addition, invoking `libc::execve` inside `pre_exec` bypasses any post-`pre_exec` setup performed by `std::process::Command::spawn`.
  - Refactor so the lifetime relationship is enforced structurally (e.g. a helper that owns `PreparedExec` across `cmd.spawn()` or avoids smuggling borrowed pointers through `usize`, and if `execve` in `pre_exec` is still required to prevent `ENOEXEC` `/bin/sh` fallback, mark the internal FFI helper `unsafe fn` with explicit lifetime invariants or verify whether `std::process::Command` on Rust 1.95 already avoids `/bin/sh` fallback when given an explicit resolved path).
- **Fix `ManagedWorker::terminate` reap-before-kill race (`src/cli/workflow.rs`)**:
  - `ManagedWorker::terminate` asserts `// SAFETY: ... the monitor thread has not reaped pid yet`, but `spawn_worker_monitor` calls `child.wait()` outside `worker.state` and only sets `guard.reaped = true` afterward. That leaves a window where `pid` has already been reaped while `terminate` still calls `libc::kill(-pgid, ...)`.
  - Use `waitid(P_PID, pid, ..., WEXITED | WNOWAIT)` (matching `src/process.rs`) before synchronizing with `terminate` and calling `child.wait()`, or otherwise guarantee that `child.wait()` never reaps `pid` while `terminate` can still signal `-pgid`.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Ensure existing `ENOEXEC` (exit 127, no `/bin/sh` fallback), signal-forwarding, and parallel worker termination tests continue to pass.
